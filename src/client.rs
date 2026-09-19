use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures::StreamExt;
use opcua::client::custom_types::DataTypeTreeBuilder;
use opcua::client::{
    ClientBuilder, DataChangeCallback, IdentityToken, Session, SessionConnectMode,
    SessionPollResult,
};
use opcua::crypto::SecurityPolicy;
use opcua::types::custom::{DynamicStructure, DynamicTypeLoader};
use opcua::types::json::{JsonEncodable, JsonStreamWriter, JsonWriter};
use opcua::types::{
    Argument, Array, AttributeId, BrowseDescription, BrowseDescriptionResultMask, BrowseDirection,
    BrowseResult, ByteString, CallMethodRequest, DataTypeId, DataValue, EndpointDescription,
    ExpandedNodeId, Guid, Identifier, LocalizedText, MessageSecurityMode,
    MonitoredItemCreateRequest, MonitoringMode, MonitoringParameters, NodeClass, NodeClassMask,
    NodeId, NumericRange, QualifiedName, ReadValueId, ReferenceDescription, ReferenceTypeId,
    TimestampsToReturn, TryFromVariant, TypeLoader, UAString, UserTokenType, Variant,
    VariantScalarTypeId, WriteValue,
};
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::messages::UiUpdate;

use crate::types::{
    AttrSpec, AuthMode, AuthSpec, EndpointInfo, MethodArgument, MethodCallOutcome, MethodSignature,
    NodeAttribute, NodeSummary, ReferenceRow, SecurityMode, TreeChild, ValueTree, WriteTarget,
};

struct Connected {
    session: Arc<Session>,
    event_loop: JoinHandle<()>,
    sub: Option<SubState>,
}

struct SubState {
    sub_id: u32,
    items: HashMap<NodeId, u32>,
    next_handle: u32,
}

struct ItemTicket {
    sub_id: u32,
    client_handle: u32,
}

enum State {
    Disconnected,
    Connected(Connected),
}

pub struct UaClient {
    state: Mutex<State>,
    /// Passed to `ClientBuilder::verify_server_certs`. Off by default because
    /// many real servers (Beckhoff TwinCAT, several Siemens setups, NAT'd
    /// deployments) ship certificates whose hostname or application URI do
    /// not match the address the client uses; a warning is logged at startup.
    verify_certificate_metadata: AtomicBool,
}

impl Default for UaClient {
    fn default() -> Self {
        Self::new()
    }
}

impl UaClient {
    pub fn set_verify_cert_metadata(&self, on: bool) {
        self.verify_certificate_metadata
            .store(on, Ordering::Relaxed);
    }

    pub fn new() -> Self {
        warn_insecure_default();
        Self {
            state: Mutex::new(State::Disconnected),
            verify_certificate_metadata: AtomicBool::new(false),
        }
    }

    pub async fn connect(
        &self,
        endpoint_url: &str,
        endpoint: Option<&EndpointInfo>,
        auth: &AuthSpec,
        update_tx: mpsc::UnboundedSender<UiUpdate>,
    ) -> Result<()> {
        let mut guard = self.state.lock().await;
        if matches!(*guard, State::Connected(_)) {
            return Err(anyhow!("already connected"));
        }

        let verify = self.verify_certificate_metadata.load(Ordering::Relaxed);
        let mut client = build_client(verify, SESSION_RETRY_FOREVER)?;

        let (policy_uri, mode) = match endpoint {
            Some(ep) => (
                ep.security_policy_uri.clone(),
                security_mode_to_message_mode(ep.security_mode),
            ),
            None => (
                SecurityPolicy::None.to_uri().to_string(),
                MessageSecurityMode::None,
            ),
        };
        let identity = build_identity_token(auth)?;
        if mode != MessageSecurityMode::None {
            log_client_cert_hint();
        }

        // Fetch the server's endpoints ourselves so we have the full
        // EndpointDescription (with server_certificate + user_identity_tokens),
        // then connect_to_endpoint_directly. This sidesteps a Beckhoff/PLC
        // quirk where servers return endpoints with internal hostnames the
        // client can't resolve — `connect_to_matching_endpoint` would obey the
        // server-reported URL and fail at TCP-resolve time. We always force the
        // transport URL back to whatever the user actually typed.
        let descriptions = fetch_endpoints(verify, endpoint_url).await?;
        let mut matched = descriptions
            .into_iter()
            .find(|d| d.security_policy_uri.as_ref() == policy_uri && d.security_mode == mode)
            .ok_or_else(|| {
                anyhow!(
                    "server has no endpoint with policy '{}' and mode {:?}",
                    policy_uri,
                    mode
                )
            })?;
        let reported_url = matched.endpoint_url.as_ref().to_string();
        if !reported_url.is_empty() && reported_url != endpoint_url {
            tracing::info!(
                "server endpoint URL is {reported_url}; forcing transport to typed URL {endpoint_url}"
            );
        }
        matched.endpoint_url = endpoint_url.into();

        let (session, event_loop) = client
            .connect_to_endpoint_directly(matched, identity)
            .map_err(|e| {
                let msg = e.to_string();
                let lower = msg.to_lowercase();
                if lower.contains("uriinvalid") {
                    tracing::error!(
                        "certificate URI mismatch (BadCertificateUriInvalid). \
                         Delete the pki/ folder and reconnect to regenerate the cert with the current application URI \"{}\".",
                        APPLICATION_URI
                    );
                } else if looks_like_cert_trust_error(&lower) {
                    tracing::error!(
                        "server rejected the client certificate. \
                         Mark pki/own/cert.der as trusted in the server's PKI store and try again."
                    );
                }
                anyhow!("connect_to_endpoint_directly failed: {e}")
            })?;

        let handle = tokio::spawn(async move {
            let mut stream = std::pin::pin!(event_loop.enter());
            while let Some(res) = stream.next().await {
                match res {
                    Ok(SessionPollResult::ConnectionLost(_)) => {
                        let _ = update_tx.send(UiUpdate::ConnectionLost);
                    }
                    Ok(SessionPollResult::Reconnected(mode)) => {
                        let fresh = matches!(mode, SessionConnectMode::NewSession(_));
                        let _ = update_tx.send(UiUpdate::Reconnected { fresh });
                    }
                    Ok(SessionPollResult::ReconnectFailed(code)) => {
                        let _ = update_tx.send(UiUpdate::ReconnectFailed(code.to_string()));
                    }
                    _ => {}
                }
            }
        });
        let session_for_wait = session.clone();
        let connected = tokio::time::timeout(
            INITIAL_CONNECT_TIMEOUT,
            session_for_wait.wait_for_connection(),
        )
        .await;
        if !matches!(connected, Ok(true)) {
            let _ = tokio::time::timeout(DISCONNECT_TIMEOUT, session.disconnect()).await;
            handle.abort();
            return Err(anyhow!("failed to establish connection"));
        }

        if let Err(e) = register_dynamic_type_loader(&session).await {
            tracing::warn!("dynamic type loader setup failed: {e}");
        }

        *guard = State::Connected(Connected {
            session,
            event_loop: handle,
            sub: None,
        });
        Ok(())
    }

    /// Build the OPC UA Part 4 Annex A.2 RelativePath text for `node_id` by
    /// walking inverse hierarchical references back to the Root folder.
    pub async fn browse_path(&self, node_id: &NodeId) -> Result<String> {
        const MAX_DEPTH: usize = 64;
        let session = self.session().await?;
        let root = NodeId::new(0, opcua::types::ObjectId::RootFolder as u32);

        let mut segments: Vec<String> = Vec::new();
        let mut current = node_id.clone();
        for _ in 0..MAX_DEPTH {
            if current == root {
                break;
            }
            let bn = read_browse_name(&session, &current).await?;
            segments.push(bn);
            match read_inverse_parent(&session, &current).await? {
                Some(p) => current = p,
                None => break,
            }
        }
        segments.reverse();
        Ok(if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        })
    }

    /// Return the path of NodeIds from the topmost reachable ancestor (typically
    /// Root) down to and including `node_id`.
    pub async fn node_path(&self, node_id: &NodeId) -> Result<Vec<NodeId>> {
        const MAX_DEPTH: usize = 64;
        let session = self.session().await?;
        let root = NodeId::new(0, opcua::types::ObjectId::RootFolder as u32);

        let mut path = vec![node_id.clone()];
        let mut current = node_id.clone();
        for _ in 0..MAX_DEPTH {
            if current == root {
                break;
            }
            match read_inverse_parent(&session, &current).await? {
                Some(parent) => {
                    path.push(parent.clone());
                    current = parent;
                }
                None => break,
            }
        }
        path.reverse();
        Ok(path)
    }

    /// Resolve a textual browse path like "/Objects/Server/ServerStatus" into
    /// the matching NodeId by walking hierarchical references from RootFolder.
    /// A leading "Root" segment is accepted as a no-op. Segments may be plain
    /// names (namespace 0) or "N:Name" for explicit namespaces.
    pub async fn resolve_browse_path(&self, text: &str) -> Result<NodeId> {
        let session = self.session().await?;
        let root = NodeId::new(0, opcua::types::ObjectId::RootFolder as u32);

        let mut segments = split_path_segments(text);
        if segments
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("Root"))
        {
            segments.remove(0);
        }
        if segments.is_empty() {
            return Ok(root);
        }

        let mut current = root;
        let mut walked = String::new();
        for seg in &segments {
            let target = parse_qualified_name(seg);
            match find_child_by_browse_name(&session, &current, &target).await? {
                Some(next) => {
                    walked.push('/');
                    walked.push_str(seg);
                    current = next;
                }
                None => {
                    return Err(anyhow!(
                        "no child '{seg}' under {current} (resolved {walked} so far)"
                    ));
                }
            }
        }
        Ok(current)
    }

    pub async fn discover_endpoints(&self, endpoint_url: &str) -> Result<Vec<EndpointInfo>> {
        let verify = self.verify_certificate_metadata.load(Ordering::Relaxed);
        Ok(fetch_endpoints(verify, endpoint_url)
            .await?
            .into_iter()
            .map(endpoint_description_to_info)
            .collect())
    }

    pub async fn disconnect(&self) -> Result<()> {
        let mut guard = self.state.lock().await;
        let connected = match std::mem::replace(&mut *guard, State::Disconnected) {
            State::Connected(c) => c,
            State::Disconnected => return Ok(()),
        };
        let _ = connected.session.disconnect().await;
        let _ = connected.event_loop.await;
        Ok(())
    }

    /// Drop the client-side subscription bookkeeping so the next `subscribe`
    /// creates a fresh server-side subscription. Used after reconnecting to a
    /// new session, where the previous subscription and monitored items no
    /// longer exist on the server.
    pub async fn reset_subscription_state(&self) {
        let mut guard = self.state.lock().await;
        if let State::Connected(c) = &mut *guard {
            c.sub = None;
        }
    }

    async fn session(&self) -> Result<Arc<Session>> {
        let guard = self.state.lock().await;
        match &*guard {
            State::Connected(c) => Ok(c.session.clone()),
            State::Disconnected => Err(anyhow!("not connected")),
        }
    }

    pub async fn browse_children(&self, node_id: &NodeId) -> Result<Vec<TreeChild>> {
        let session = self.session().await?;
        let desc = browse_hierarchical(node_id.clone());
        let refs = browse_all(&session, desc).await?;

        let mut seen: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        let mut children: Vec<TreeChild> = Vec::with_capacity(refs.len());
        for r in &refs {
            if is_excluded_tree_reference(&r.reference_type_id) {
                continue;
            }
            let child = reference_to_tree_child(r);
            if seen.insert(child.node_id.clone()) {
                children.push(child);
            }
        }
        let target_ids: Vec<NodeId> = children.iter().map(|c| c.node_id.clone()).collect();
        let has_kids = has_children_batch(&session, &target_ids).await;
        for (child, hk) in children.iter_mut().zip(has_kids) {
            child.has_children = hk;
        }
        Ok(children)
    }

    pub async fn read_node_summary(&self, node_id: &NodeId) -> Result<NodeSummary> {
        let session = self.session().await?;
        let to_read: Vec<ReadValueId> = ALL_ATTRIBUTES
            .iter()
            .map(|(a, _)| ReadValueId::new(node_id.clone(), *a))
            .collect();
        let values = session
            .read(&to_read, TimestampsToReturn::Both, 0.0)
            .await
            .map_err(|s| anyhow!("read failed: {s}"))?;

        let mut attributes: Vec<NodeAttribute> = Vec::new();
        for ((attr_id, name), dv) in ALL_ATTRIBUTES.iter().zip(values.iter()) {
            if !attribute_status_ok(dv) {
                continue;
            }
            let Some(v) = dv.value.as_ref() else { continue };
            let tree = format_attribute_value(*attr_id, v, &session);
            attributes.push(NodeAttribute {
                name: name.to_string(),
                value: tree,
            });
            if matches!(attr_id, AttributeId::Value) {
                if let Some(s) = dv.status.map(|s| s.to_string()) {
                    attributes.push(NodeAttribute {
                        name: "StatusCode".to_string(),
                        value: ValueTree::Leaf(s),
                    });
                }
                if let Some(t) = dv.source_timestamp.as_ref() {
                    attributes.push(NodeAttribute {
                        name: "SourceTimestamp".to_string(),
                        value: ValueTree::Leaf(t.to_string()),
                    });
                }
                if let Some(t) = dv.server_timestamp.as_ref() {
                    attributes.push(NodeAttribute {
                        name: "ServerTimestamp".to_string(),
                        value: ValueTree::Leaf(t.to_string()),
                    });
                }
            }
        }
        attributes.sort_by(|a, b| {
            let rank = |n: &str| if n == "Value" { 0 } else { 1 };
            rank(&a.name)
                .cmp(&rank(&b.name))
                .then_with(|| a.name.cmp(&b.name))
        });

        Ok(NodeSummary {
            node_id: node_id.clone(),
            attributes,
        })
    }

    pub async fn read_method_signature(&self, method_node_id: &NodeId) -> Result<MethodSignature> {
        let session = self.session().await?;
        let node_class = read_node_class(&session, method_node_id).await?;
        if node_class != NodeClass::Method {
            return Err(anyhow!(
                "node {method_node_id} is not a Method ({node_class:?})"
            ));
        }
        let parent_object = read_inverse_parent(&session, method_node_id)
            .await?
            .ok_or_else(|| anyhow!("method has no parent object"))?;
        let method_display_name = read_display_name(&session, method_node_id)
            .await
            .unwrap_or_else(|_| method_node_id.to_string());

        let (inputs_node, outputs_node) =
            find_argument_properties(&session, method_node_id).await?;
        let inputs = match inputs_node {
            Some(n) => read_argument_list(&session, &n).await?,
            None => Vec::new(),
        };
        let outputs = match outputs_node {
            Some(n) => read_argument_list(&session, &n).await?,
            None => Vec::new(),
        };

        let mut input_args = Vec::with_capacity(inputs.len());
        for a in inputs {
            input_args.push(argument_to_method_argument(&session, a).await);
        }
        let mut output_args = Vec::with_capacity(outputs.len());
        for a in outputs {
            output_args.push(argument_to_method_argument(&session, a).await);
        }

        Ok(MethodSignature {
            parent_object,
            method_node: method_node_id.clone(),
            method_display_name,
            inputs: input_args,
            outputs: output_args,
        })
    }

    pub async fn call_method(
        &self,
        parent_object: &NodeId,
        method_node_id: &NodeId,
        inputs: Vec<Variant>,
    ) -> Result<MethodCallOutcome> {
        let session = self.session().await?;
        let request = CallMethodRequest {
            object_id: parent_object.clone(),
            method_id: method_node_id.clone(),
            input_arguments: Some(inputs),
        };
        let r = session
            .call_one(request)
            .await
            .map_err(|s| anyhow!("call failed: {s}"))?;
        let status = r.status_code.to_string();
        let outputs = r
            .output_arguments
            .unwrap_or_default()
            .iter()
            .map(|v| variant_to_tree(&session, v))
            .collect();
        let input_arg_errors = r
            .input_argument_results
            .unwrap_or_default()
            .into_iter()
            .map(|s| {
                if s.is_good() {
                    None
                } else {
                    Some(s.to_string())
                }
            })
            .collect();
        Ok(MethodCallOutcome {
            status,
            outputs,
            input_arg_errors,
        })
    }

    pub async fn subscribe(
        &self,
        node: NodeId,
        tx: mpsc::UnboundedSender<UiUpdate>,
    ) -> Result<String> {
        let session = self.session().await?;
        let ticket = self.reserve_monitored_item(&session, &node, tx).await?;
        if let Some(handle) = ticket {
            let mi_id =
                create_value_monitored_item(&session, handle.sub_id, &node, handle.client_handle)
                    .await?;
            self.record_monitored_item(handle.sub_id, node.clone(), mi_id)
                .await;
        }
        Ok(read_display_name(&session, &node)
            .await
            .unwrap_or_else(|_| node.to_string()))
    }

    async fn reserve_monitored_item(
        &self,
        session: &Arc<Session>,
        node: &NodeId,
        tx: mpsc::UnboundedSender<UiUpdate>,
    ) -> Result<Option<ItemTicket>> {
        let mut guard = self.state.lock().await;
        let State::Connected(connected) = &mut *guard else {
            return Err(anyhow!("not connected"));
        };
        if connected.sub.is_none() {
            let sub_id = create_data_change_subscription(session, tx).await?;
            connected.sub = Some(SubState {
                sub_id,
                items: HashMap::new(),
                next_handle: 1,
            });
        }
        let sub = connected.sub.as_mut().unwrap();
        if sub.items.contains_key(node) {
            return Ok(None);
        }
        let client_handle = sub.next_handle;
        sub.next_handle = sub.next_handle.wrapping_add(1).max(1);
        Ok(Some(ItemTicket {
            sub_id: sub.sub_id,
            client_handle,
        }))
    }

    async fn record_monitored_item(&self, sub_id: u32, node: NodeId, mi_id: u32) {
        let mut guard = self.state.lock().await;
        if let State::Connected(Connected { sub: Some(sub), .. }) = &mut *guard
            && sub.sub_id == sub_id
        {
            sub.items.insert(node, mi_id);
        }
    }

    pub async fn unsubscribe(&self, node: &NodeId) -> Result<()> {
        let (session, sub_id, mi_id, delete_subscription) = {
            let mut guard = self.state.lock().await;
            let State::Connected(connected) = &mut *guard else {
                return Err(anyhow!("not connected"));
            };
            let Some(sub) = connected.sub.as_mut() else {
                return Err(anyhow!("no active subscription"));
            };
            let Some(mi_id) = sub.items.remove(node) else {
                return Err(anyhow!("node {node} is not subscribed"));
            };
            let sub_id = sub.sub_id;
            let last_item = sub.items.is_empty();
            if last_item {
                connected.sub = None;
            }
            (connected.session.clone(), sub_id, mi_id, last_item)
        };

        session
            .delete_monitored_items(sub_id, &[mi_id])
            .await
            .map_err(|s| anyhow!("delete_monitored_items failed: {s}"))?;
        if delete_subscription {
            session
                .delete_subscription(sub_id)
                .await
                .map_err(|s| anyhow!("delete_subscription failed: {s}"))?;
        }
        Ok(())
    }

    pub async fn read_write_target(&self, node: &NodeId, attr_name: &str) -> Result<WriteTarget> {
        let session = self.session().await?;
        if attr_name == "Value" {
            return read_value_write_target(&session, node).await;
        }
        let Some((attr_id, spec)) = fixed_attribute_spec(attr_name) else {
            return Err(anyhow!("attribute {attr_name} is not editable yet"));
        };
        let to_read = vec![ReadValueId::new(node.clone(), attr_id)];
        let values = session
            .read(&to_read, TimestampsToReturn::Neither, 0.0)
            .await
            .map_err(|s| anyhow!("read failed: {s}"))?;
        let dv = values
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("missing attribute value"))?;
        let current_value = format_attribute_current(&session, &spec, dv.value.as_ref());
        let type_label = fixed_type_label(&spec).to_string();
        Ok(WriteTarget {
            spec,
            type_label,
            current_value,
        })
    }

    pub async fn write_attribute(
        &self,
        node: &NodeId,
        attr_name: &str,
        value: Variant,
    ) -> Result<()> {
        let attr_id = if attr_name == "Value" {
            AttributeId::Value
        } else {
            fixed_attribute_spec(attr_name)
                .map(|(id, _)| id)
                .ok_or_else(|| anyhow!("attribute {attr_name} is not editable yet"))?
        };
        let session = self.session().await?;
        let wv = WriteValue {
            node_id: node.clone(),
            attribute_id: attr_id as u32,
            index_range: NumericRange::default(),
            value: DataValue {
                value: Some(value),
                ..Default::default()
            },
        };
        let results = session
            .write(&[wv])
            .await
            .map_err(|s| anyhow!("write failed: {s}"))?;
        let status = results
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("empty write result"))?;
        if !status.is_good() {
            return Err(anyhow!("write status: {status}"));
        }
        Ok(())
    }

    pub async fn browse_references(&self, node_id: &NodeId) -> Result<Vec<ReferenceRow>> {
        let session = self.session().await?;
        let desc = BrowseDescription {
            node_id: node_id.clone(),
            browse_direction: BrowseDirection::Both,
            reference_type_id: NodeId::new(0, ReferenceTypeId::References as u32),
            include_subtypes: true,
            node_class_mask: NodeClassMask::all().bits(),
            result_mask: BrowseDescriptionResultMask::all().bits(),
        };
        let refs = browse_all(&session, desc).await?;

        let mut rows = Vec::with_capacity(refs.len());
        for r in refs {
            rows.push(reference_to_row(&session, r).await);
        }
        Ok(rows)
    }
}

async fn create_data_change_subscription(
    session: &Arc<Session>,
    tx: mpsc::UnboundedSender<UiUpdate>,
) -> Result<u32> {
    let session_for_cb = session.clone();
    let callback = DataChangeCallback::new(move |dv, item| {
        let node = item.item_to_monitor().node_id.clone();
        let (value, status, timestamp) = format_data_change(&session_for_cb, &dv);
        let _ = tx.send(UiUpdate::DataChange {
            node,
            value,
            status,
            timestamp,
        });
    });
    session
        .create_subscription(Duration::from_millis(500), 1200, 100, 0, 0, true, callback)
        .await
        .map_err(|s| anyhow!("create_subscription failed: {s}"))
}

async fn create_value_monitored_item(
    session: &Session,
    sub_id: u32,
    node: &NodeId,
    client_handle: u32,
) -> Result<u32> {
    let request = MonitoredItemCreateRequest {
        item_to_monitor: ReadValueId {
            node_id: node.clone(),
            attribute_id: AttributeId::Value as u32,
            ..Default::default()
        },
        monitoring_mode: MonitoringMode::Reporting,
        requested_parameters: MonitoringParameters {
            client_handle,
            sampling_interval: 0.0,
            queue_size: 10,
            discard_oldest: true,
            ..Default::default()
        },
    };
    let results = session
        .create_monitored_items(sub_id, TimestampsToReturn::Both, vec![request])
        .await
        .map_err(|s| anyhow!("create_monitored_items failed: {s}"))?;
    let created = results
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("empty create_monitored_items result"))?;
    let status = created.result.status_code;
    if !status.is_good() {
        return Err(anyhow!("monitored item rejected: {status}"));
    }
    Ok(created.result.monitored_item_id)
}

async fn read_node_class(session: &Session, node_id: &NodeId) -> Result<NodeClass> {
    let to_read = vec![ReadValueId::new(node_id.clone(), AttributeId::NodeClass)];
    let values = session
        .read(&to_read, TimestampsToReturn::Neither, 0.0)
        .await
        .map_err(|s| anyhow!("read NodeClass failed: {s}"))?;
    let v = values
        .into_iter()
        .next()
        .and_then(|v| v.value)
        .ok_or_else(|| anyhow!("NodeClass attribute missing for {node_id}"))?;
    match v {
        Variant::Int32(i) => {
            NodeClass::try_from(i).map_err(|_| anyhow!("invalid NodeClass {i} for {node_id}"))
        }
        other => Err(anyhow!("unexpected NodeClass variant: {other:?}")),
    }
}

async fn read_display_name(session: &Session, node_id: &NodeId) -> Result<String> {
    let to_read = vec![ReadValueId::new(node_id.clone(), AttributeId::DisplayName)];
    let values = session
        .read(&to_read, TimestampsToReturn::Neither, 0.0)
        .await
        .map_err(|s| anyhow!("read DisplayName failed: {s}"))?;
    let text = values
        .into_iter()
        .next()
        .and_then(|v| v.value)
        .and_then(|v| match v {
            Variant::LocalizedText(t) => Some(t.text.to_string()),
            _ => None,
        });
    Ok(text.unwrap_or_else(|| node_id.to_string()))
}

async fn find_argument_properties(
    session: &Session,
    method_node_id: &NodeId,
) -> Result<(Option<NodeId>, Option<NodeId>)> {
    let desc = BrowseDescription {
        node_id: method_node_id.clone(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: NodeId::new(0, ReferenceTypeId::HasProperty as u32),
        include_subtypes: true,
        node_class_mask: NodeClassMask::VARIABLE.bits(),
        result_mask: BrowseDescriptionResultMask::all().bits(),
    };
    let mut results = session
        .browse(&[desc], 0, None)
        .await
        .map_err(|s| anyhow!("browse properties failed: {s}"))?;
    let refs = results.pop().and_then(|r| r.references).unwrap_or_default();
    let mut inputs = None;
    let mut outputs = None;
    for r in refs {
        if r.browse_name.namespace_index != 0 {
            continue;
        }
        match r.browse_name.name.as_ref() {
            "InputArguments" => inputs = Some(r.node_id.node_id),
            "OutputArguments" => outputs = Some(r.node_id.node_id),
            _ => {}
        }
    }
    Ok((inputs, outputs))
}

async fn read_argument_list(session: &Session, property_node: &NodeId) -> Result<Vec<Argument>> {
    let to_read = vec![ReadValueId::new(property_node.clone(), AttributeId::Value)];
    let values = session
        .read(&to_read, TimestampsToReturn::Neither, 0.0)
        .await
        .map_err(|s| anyhow!("read {property_node} failed: {s}"))?;
    let Some(variant) = values.into_iter().next().and_then(|v| v.value) else {
        return Ok(Vec::new());
    };
    if matches!(variant, Variant::Empty) {
        return Ok(Vec::new());
    }
    <Vec<Argument>>::try_from_variant(variant)
        .map_err(|e| anyhow!("decode Argument array failed: {e}"))
}

async fn argument_to_method_argument(session: &Session, a: Argument) -> MethodArgument {
    let type_label = data_type_label(session, &a.data_type, a.value_rank).await;
    MethodArgument {
        name: a.name.to_string(),
        description: a.description.text.to_string(),
        data_type: a.data_type,
        value_rank: a.value_rank,
        type_label,
    }
}

async fn data_type_label(session: &Session, data_type: &NodeId, value_rank: i32) -> String {
    let base = match builtin_data_type_label(data_type) {
        Some(s) => s,
        None => read_display_name(session, data_type)
            .await
            .unwrap_or_else(|_| data_type.to_string()),
    };
    if value_rank >= 1 {
        format!("{base}[]")
    } else {
        base
    }
}

fn numeric_ns0(id: &NodeId) -> Option<u32> {
    match (id.namespace, &id.identifier) {
        (0, Identifier::Numeric(n)) => Some(*n),
        _ => None,
    }
}

fn builtin_data_type(id: &NodeId) -> Option<DataTypeId> {
    numeric_ns0(id).and_then(|n| DataTypeId::try_from(n).ok())
}

fn builtin_data_type_label(id: &NodeId) -> Option<String> {
    builtin_data_type(id).map(|dt| format!("{dt:?}"))
}

async fn read_value_write_target(session: &Session, node: &NodeId) -> Result<WriteTarget> {
    let to_read = vec![
        ReadValueId::new(node.clone(), AttributeId::DataType),
        ReadValueId::new(node.clone(), AttributeId::ValueRank),
        ReadValueId::new(node.clone(), AttributeId::Value),
    ];
    let values = session
        .read(&to_read, TimestampsToReturn::Neither, 0.0)
        .await
        .map_err(|s| anyhow!("read failed: {s}"))?;
    let mut iter = values.into_iter();
    let data_type_dv = iter.next().ok_or_else(|| anyhow!("missing DataType"))?;
    let value_rank_dv = iter.next().ok_or_else(|| anyhow!("missing ValueRank"))?;
    let value_dv = iter.next().ok_or_else(|| anyhow!("missing Value"))?;

    let data_type = match data_type_dv.value {
        Some(Variant::NodeId(n)) => *n,
        other => return Err(anyhow!("unexpected DataType variant: {other:?}")),
    };
    let value_rank = match value_rank_dv.value {
        Some(Variant::Int32(i)) => i,
        Some(Variant::Empty) | None => -1,
        other => return Err(anyhow!("unexpected ValueRank variant: {other:?}")),
    };
    let type_label = data_type_label(session, &data_type, value_rank).await;
    let current_value = match value_dv.value.as_ref() {
        Some(v) => variant_to_tree(session, v).format_inline(),
        None => String::new(),
    };
    Ok(WriteTarget {
        spec: AttrSpec::Value {
            data_type,
            value_rank,
        },
        type_label,
        current_value,
    })
}

fn fixed_attribute_spec(attr_name: &str) -> Option<(AttributeId, AttrSpec)> {
    Some(match attr_name {
        "DisplayName" => (AttributeId::DisplayName, AttrSpec::LocalizedText),
        "Description" => (AttributeId::Description, AttrSpec::LocalizedText),
        "BrowseName" => (AttributeId::BrowseName, AttrSpec::QualifiedName),
        "Historizing" => (AttributeId::Historizing, AttrSpec::Boolean),
        "Executable" => (AttributeId::Executable, AttrSpec::Boolean),
        "UserExecutable" => (AttributeId::UserExecutable, AttrSpec::Boolean),
        "IsAbstract" => (AttributeId::IsAbstract, AttrSpec::Boolean),
        "Symmetric" => (AttributeId::Symmetric, AttrSpec::Boolean),
        "ContainsNoLoops" => (AttributeId::ContainsNoLoops, AttrSpec::Boolean),
        "WriteMask" => (AttributeId::WriteMask, AttrSpec::UInt32),
        "UserWriteMask" => (AttributeId::UserWriteMask, AttrSpec::UInt32),
        "AccessLevelEx" => (AttributeId::AccessLevelEx, AttrSpec::UInt32),
        "AccessLevel" => (AttributeId::AccessLevel, AttrSpec::Byte),
        "UserAccessLevel" => (AttributeId::UserAccessLevel, AttrSpec::Byte),
        "EventNotifier" => (AttributeId::EventNotifier, AttrSpec::Byte),
        "MinimumSamplingInterval" => (AttributeId::MinimumSamplingInterval, AttrSpec::Double),
        "ValueRank" => (AttributeId::ValueRank, AttrSpec::Int32),
        _ => return None,
    })
}

fn fixed_type_label(spec: &AttrSpec) -> &'static str {
    match spec {
        AttrSpec::Value { .. } => "Value",
        AttrSpec::LocalizedText => "LocalizedText",
        AttrSpec::QualifiedName => "QualifiedName",
        AttrSpec::Boolean => "Boolean",
        AttrSpec::UInt32 => "UInt32",
        AttrSpec::Byte => "Byte",
        AttrSpec::Double => "Double",
        AttrSpec::Int32 => "Int32",
    }
}

fn format_attribute_current(session: &Session, spec: &AttrSpec, value: Option<&Variant>) -> String {
    let Some(v) = value else { return String::new() };
    if matches!(spec, AttrSpec::QualifiedName)
        && let Variant::QualifiedName(q) = v
    {
        return if q.namespace_index == 0 {
            q.name.to_string()
        } else {
            format!("{}:{}", q.namespace_index, q.name)
        };
    }
    variant_to_tree(session, v).format_inline()
}

pub fn parse_attribute_value(spec: &AttrSpec, input: &str) -> Result<Variant, String> {
    let s = input.trim();
    match spec {
        AttrSpec::Value {
            data_type,
            value_rank,
        } => parse_variant(input, data_type, *value_rank),
        AttrSpec::LocalizedText => Ok(Variant::LocalizedText(Box::new(LocalizedText::from(s)))),
        AttrSpec::QualifiedName => Ok(Variant::QualifiedName(Box::new(parse_qualified_name(s)))),
        AttrSpec::Boolean => s
            .parse::<bool>()
            .map(Variant::Boolean)
            .map_err(|e| format!("invalid Boolean: {e}")),
        AttrSpec::UInt32 => s
            .parse::<u32>()
            .map(Variant::UInt32)
            .map_err(|e| format!("invalid UInt32: {e}")),
        AttrSpec::Byte => s
            .parse::<u8>()
            .map(Variant::Byte)
            .map_err(|e| format!("invalid Byte: {e}")),
        AttrSpec::Double => s
            .parse::<f64>()
            .map(Variant::Double)
            .map_err(|e| format!("invalid Double: {e}")),
        AttrSpec::Int32 => s
            .parse::<i32>()
            .map(Variant::Int32)
            .map_err(|e| format!("invalid Int32: {e}")),
    }
}

/// Parse a user-typed string into a `Variant` of the expected `data_type`.
/// Honors `value_rank`: rank ≥ 1 expects comma-separated values.
pub fn parse_variant(input: &str, data_type: &NodeId, value_rank: i32) -> Result<Variant, String> {
    let is_array = value_rank >= 1;
    let scalar_type = builtin_scalar_type(data_type)
        .ok_or_else(|| format!("unsupported data type: {data_type}"))?;
    if !is_array {
        return parse_scalar(input.trim(), scalar_type);
    }
    let trimmed = input.trim().trim_start_matches('[').trim_end_matches(']');
    let tokens: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split(',').map(|s| s.trim()).collect()
    };
    let mut variants = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        let v = parse_scalar(t, scalar_type).map_err(|e| format!("item {i}: {e}"))?;
        variants.push(v);
    }
    let variant_type = scalar_type_to_variant_scalar(scalar_type);
    let array = Array::new(variant_type, variants).map_err(|e| format!("array build: {e}"))?;
    Ok(Variant::Array(Box::new(array)))
}

#[derive(Clone, Copy)]
enum ScalarType {
    Boolean,
    SByte,
    Byte,
    Int16,
    UInt16,
    Int32,
    UInt32,
    Int64,
    UInt64,
    Float,
    Double,
    String,
    NodeId,
    Guid,
}

fn builtin_scalar_type(id: &NodeId) -> Option<ScalarType> {
    Some(match builtin_data_type(id)? {
        DataTypeId::Boolean => ScalarType::Boolean,
        DataTypeId::SByte => ScalarType::SByte,
        DataTypeId::Byte => ScalarType::Byte,
        DataTypeId::Int16 => ScalarType::Int16,
        DataTypeId::UInt16 => ScalarType::UInt16,
        DataTypeId::Int32 => ScalarType::Int32,
        DataTypeId::UInt32 => ScalarType::UInt32,
        DataTypeId::Int64 => ScalarType::Int64,
        DataTypeId::UInt64 => ScalarType::UInt64,
        DataTypeId::Float => ScalarType::Float,
        DataTypeId::Double => ScalarType::Double,
        DataTypeId::String => ScalarType::String,
        DataTypeId::NodeId => ScalarType::NodeId,
        DataTypeId::Guid => ScalarType::Guid,
        _ => return None,
    })
}

fn scalar_type_to_variant_scalar(t: ScalarType) -> VariantScalarTypeId {
    match t {
        ScalarType::Boolean => VariantScalarTypeId::Boolean,
        ScalarType::SByte => VariantScalarTypeId::SByte,
        ScalarType::Byte => VariantScalarTypeId::Byte,
        ScalarType::Int16 => VariantScalarTypeId::Int16,
        ScalarType::UInt16 => VariantScalarTypeId::UInt16,
        ScalarType::Int32 => VariantScalarTypeId::Int32,
        ScalarType::UInt32 => VariantScalarTypeId::UInt32,
        ScalarType::Int64 => VariantScalarTypeId::Int64,
        ScalarType::UInt64 => VariantScalarTypeId::UInt64,
        ScalarType::Float => VariantScalarTypeId::Float,
        ScalarType::Double => VariantScalarTypeId::Double,
        ScalarType::String => VariantScalarTypeId::String,
        ScalarType::NodeId => VariantScalarTypeId::NodeId,
        ScalarType::Guid => VariantScalarTypeId::Guid,
    }
}

fn parse_scalar(s: &str, t: ScalarType) -> Result<Variant, String> {
    if matches!(t, ScalarType::String) {
        return Ok(Variant::String(UAString::from(s)));
    }
    if s.is_empty() {
        return Err("value required".to_string());
    }
    Ok(match t {
        ScalarType::Boolean => Variant::Boolean(
            s.parse::<bool>()
                .map_err(|e| format!("invalid Boolean: {e}"))?,
        ),
        ScalarType::SByte => {
            Variant::SByte(s.parse::<i8>().map_err(|e| format!("invalid SByte: {e}"))?)
        }
        ScalarType::Byte => {
            Variant::Byte(s.parse::<u8>().map_err(|e| format!("invalid Byte: {e}"))?)
        }
        ScalarType::Int16 => Variant::Int16(
            s.parse::<i16>()
                .map_err(|e| format!("invalid Int16: {e}"))?,
        ),
        ScalarType::UInt16 => Variant::UInt16(
            s.parse::<u16>()
                .map_err(|e| format!("invalid UInt16: {e}"))?,
        ),
        ScalarType::Int32 => Variant::Int32(
            s.parse::<i32>()
                .map_err(|e| format!("invalid Int32: {e}"))?,
        ),
        ScalarType::UInt32 => Variant::UInt32(
            s.parse::<u32>()
                .map_err(|e| format!("invalid UInt32: {e}"))?,
        ),
        ScalarType::Int64 => Variant::Int64(
            s.parse::<i64>()
                .map_err(|e| format!("invalid Int64: {e}"))?,
        ),
        ScalarType::UInt64 => Variant::UInt64(
            s.parse::<u64>()
                .map_err(|e| format!("invalid UInt64: {e}"))?,
        ),
        ScalarType::Float => Variant::Float(
            s.parse::<f32>()
                .map_err(|e| format!("invalid Float: {e}"))?,
        ),
        ScalarType::Double => Variant::Double(
            s.parse::<f64>()
                .map_err(|e| format!("invalid Double: {e}"))?,
        ),
        ScalarType::String => unreachable!(),
        ScalarType::NodeId => Variant::NodeId(Box::new(
            NodeId::from_str(s).map_err(|e| format!("invalid NodeId: {e}"))?,
        )),
        ScalarType::Guid => Variant::Guid(Box::new(
            Guid::from_str(s).map_err(|e| format!("invalid Guid: {e:?}"))?,
        )),
    })
}

async fn read_browse_name(session: &Session, node_id: &NodeId) -> Result<String> {
    let to_read = vec![ReadValueId::new(node_id.clone(), AttributeId::BrowseName)];
    let values = session
        .read(&to_read, TimestampsToReturn::Neither, 0.0)
        .await
        .map_err(|s| anyhow!("read BrowseName failed: {s}"))?;
    let q = values
        .into_iter()
        .next()
        .and_then(|v| v.value)
        .and_then(|v| match v {
            Variant::QualifiedName(q) => Some(*q),
            _ => None,
        });
    Ok(match q {
        Some(q) => format_path_segment(q.namespace_index, q.name.as_ref()),
        None => node_id.to_string(),
    })
}

async fn read_inverse_parent(session: &Session, node_id: &NodeId) -> Result<Option<NodeId>> {
    let desc = BrowseDescription {
        node_id: node_id.clone(),
        browse_direction: BrowseDirection::Inverse,
        reference_type_id: NodeId::new(0, ReferenceTypeId::HierarchicalReferences as u32),
        include_subtypes: true,
        node_class_mask: NodeClassMask::all().bits(),
        result_mask: BrowseDescriptionResultMask::all().bits(),
    };
    let parent = browse_all(session, desc)
        .await?
        .into_iter()
        .find(|rd| !is_excluded_tree_reference(&rd.reference_type_id))
        .map(|r| r.node_id.node_id);
    Ok(parent)
}

fn format_path_segment(ns: u16, name: &str) -> String {
    let escaped = escape_browse_name(name);
    if ns == 0 {
        escaped
    } else {
        format!("{ns}:{escaped}")
    }
}

fn escape_browse_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '&' | '/' | '.' | '<' | '>' | ':' | '#' | '!' | ';') {
            out.push('&');
        }
        out.push(c);
    }
    out
}

fn is_excluded_tree_reference(ref_type: &NodeId) -> bool {
    matches!(
        numeric_ns0(ref_type).and_then(|n| ReferenceTypeId::try_from(n).ok()),
        Some(ReferenceTypeId::HasEventSource | ReferenceTypeId::HasNotifier)
    )
}

fn browse_hierarchical(node_id: NodeId) -> BrowseDescription {
    BrowseDescription {
        node_id,
        browse_direction: BrowseDirection::Forward,
        reference_type_id: NodeId::new(0, ReferenceTypeId::HierarchicalReferences as u32),
        include_subtypes: true,
        node_class_mask: NodeClassMask::all().bits(),
        result_mask: BrowseDescriptionResultMask::all().bits(),
    }
}

fn reference_to_tree_child(r: &ReferenceDescription) -> TreeChild {
    TreeChild {
        node_id: expanded_to_local(&r.node_id),
        browse_name: r.browse_name.name.to_string(),
        display_name: r.display_name.text.to_string(),
        node_class: r.node_class,
        has_children: false,
    }
}

async fn reference_to_row(session: &Session, r: ReferenceDescription) -> ReferenceRow {
    let reference_type = resolve_reference_type_name(session, &r.reference_type_id).await;
    ReferenceRow {
        reference_type,
        is_forward: r.is_forward,
        target_node_id: expanded_to_local(&r.node_id),
        target_browse_name: r.browse_name.name.to_string(),
        target_display_name: r.display_name.text.to_string(),
        target_node_class: r.node_class,
    }
}

async fn resolve_reference_type_name(session: &Session, ref_type: &NodeId) -> String {
    let read = vec![ReadValueId::new(ref_type.clone(), AttributeId::DisplayName)];
    match session.read(&read, TimestampsToReturn::Neither, 0.0).await {
        Ok(vals) => vals
            .into_iter()
            .next()
            .and_then(|v| v.value)
            .and_then(|v| match v {
                Variant::LocalizedText(t) => Some(t.text.to_string()),
                _ => None,
            })
            .unwrap_or_else(|| ref_type.to_string()),
        Err(_) => ref_type.to_string(),
    }
}

async fn has_children_batch(session: &Session, ids: &[NodeId]) -> Vec<bool> {
    if ids.is_empty() {
        return Vec::new();
    }
    let descs: Vec<BrowseDescription> = ids
        .iter()
        .map(|id| BrowseDescription {
            node_id: id.clone(),
            browse_direction: BrowseDirection::Forward,
            reference_type_id: NodeId::new(0, ReferenceTypeId::HierarchicalReferences as u32),
            include_subtypes: true,
            node_class_mask: NodeClassMask::all().bits(),
            result_mask: BrowseDescriptionResultMask::RESULT_MASK_REFERENCE_TYPE.bits(),
        })
        .collect();
    let Ok(results) = session.browse(&descs, 0, None).await else {
        return vec![false; ids.len()];
    };
    release_continuation_points(session, &results).await;
    results
        .into_iter()
        .map(|r| {
            r.references
                .map(|refs| {
                    refs.iter()
                        .any(|rd| !is_excluded_tree_reference(&rd.reference_type_id))
                })
                .unwrap_or(false)
        })
        .collect()
}

async fn release_continuation_points(session: &Session, results: &[BrowseResult]) {
    let pending: Vec<ByteString> = results
        .iter()
        .filter(|r| !r.continuation_point.is_null())
        .map(|r| r.continuation_point.clone())
        .collect();
    if !pending.is_empty() {
        let _ = session.browse_next(true, &pending).await;
    }
}

async fn browse_all(
    session: &Session,
    desc: BrowseDescription,
) -> Result<Vec<ReferenceDescription>> {
    let mut results = session
        .browse(&[desc], 0, None)
        .await
        .map_err(|s| anyhow!("browse failed: {s}"))?;
    let mut result = results
        .pop()
        .ok_or_else(|| anyhow!("empty browse result"))?;
    let mut refs = result.references.take().unwrap_or_default();
    while !result.continuation_point.is_null() {
        let mut next = session
            .browse_next(false, &[result.continuation_point.clone()])
            .await
            .map_err(|s| anyhow!("browse_next failed: {s}"))?;
        let Some(mut page) = next.pop() else { break };
        refs.extend(page.references.take().unwrap_or_default());
        result = page;
    }
    Ok(refs)
}

fn expanded_to_local(eid: &ExpandedNodeId) -> NodeId {
    eid.node_id.clone()
}

fn log_client_cert_hint() {
    let path = std::env::current_dir()
        .unwrap_or_default()
        .join("pki/own/cert.der");
    tracing::info!(
        "encrypted connection as \"{}\" ({}); client certificate at {}",
        APPLICATION_NAME,
        APPLICATION_URI,
        path.display()
    );
    tracing::info!(
        "if the server rejects the connection, copy that file into the server's trusted certs folder"
    );
}

fn looks_like_cert_trust_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("badsecurity")
        || lower.contains("badcertificate")
        || lower.contains("certificatevalidation")
        || lower.contains("untrusted")
        || lower.contains("rejected")
}

fn build_identity_token(auth: &AuthSpec) -> Result<IdentityToken> {
    match auth.mode {
        AuthMode::Anonymous => Ok(IdentityToken::Anonymous),
        AuthMode::UserName => {
            if auth.username.is_empty() {
                return Err(anyhow!("username required"));
            }
            Ok(IdentityToken::new_user_name(
                auth.username.clone(),
                auth.password.clone(),
            ))
        }
        AuthMode::Certificate => {
            if auth.cert_path.is_empty() || auth.key_path.is_empty() {
                return Err(anyhow!("certificate and private-key paths required"));
            }
            IdentityToken::new_x509_path(&auth.cert_path, &auth.key_path)
                .map_err(|e| anyhow!("failed to load certificate/key: {e}"))
        }
    }
}

const APPLICATION_NAME: &str = "Rust OPC UA Client from FreeOpcUa";
const APPLICATION_URI: &str = "urn:FreeOpcUa:ua-client";
const INITIAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const SESSION_RETRY_FOREVER: i32 = -1;
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);

fn warn_insecure_default() {
    tracing::warn!(
        "INSECURE DEFAULT: server-certificate checks (time, hostname, application-URI) are DISABLED — trusted networks only"
    );
}

/// Discovery is a one-shot probe: the session client's endless reconnect
/// policy would otherwise make `get_server_endpoints` retry forever against
/// an unreachable address and never report the failure.
async fn fetch_endpoints(
    verify_cert_metadata: bool,
    endpoint_url: &str,
) -> Result<Vec<EndpointDescription>> {
    let client = build_client(verify_cert_metadata, 0)?;
    match tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        client.get_server_endpoints_from_url(endpoint_url),
    )
    .await
    {
        Ok(Ok(descriptions)) => Ok(descriptions),
        Ok(Err(e)) => Err(anyhow!("get_server_endpoints failed: {e}")),
        Err(_) => Err(anyhow!(
            "no response from {endpoint_url} within {}s",
            DISCOVERY_TIMEOUT.as_secs()
        )),
    }
}

fn build_client(verify_cert_metadata: bool, retry_limit: i32) -> Result<opcua::client::Client> {
    ClientBuilder::new()
        .application_name(APPLICATION_NAME)
        .application_uri(APPLICATION_URI)
        .product_uri(APPLICATION_URI)
        .trust_server_certs(true)
        .verify_server_certs(verify_cert_metadata)
        .create_sample_keypair(true)
        .session_retry_limit(retry_limit)
        .keep_alive_interval(Duration::from_secs(10))
        .max_failed_keep_alive_count(3)
        .recreate_subscriptions(false)
        .client()
        .map_err(|errs| anyhow!("failed to build OPC UA client: {errs:?}"))
}

fn security_mode_to_message_mode(m: SecurityMode) -> MessageSecurityMode {
    match m {
        SecurityMode::None => MessageSecurityMode::None,
        SecurityMode::Sign => MessageSecurityMode::Sign,
        SecurityMode::SignAndEncrypt => MessageSecurityMode::SignAndEncrypt,
    }
}

fn message_mode_to_security_mode(m: MessageSecurityMode) -> SecurityMode {
    match m {
        MessageSecurityMode::Sign => SecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt => SecurityMode::SignAndEncrypt,
        _ => SecurityMode::None,
    }
}

fn endpoint_description_to_info(ep: EndpointDescription) -> EndpointInfo {
    let policy_uri = ep.security_policy_uri.to_string();
    let policy_short = SecurityPolicy::from_str(&policy_uri)
        .map(|p| p.to_string())
        .unwrap_or_else(|_| policy_uri.clone());
    let tokens = ep.user_identity_tokens.unwrap_or_default();
    let supports_anonymous = tokens
        .iter()
        .any(|t| matches!(t.token_type, UserTokenType::Anonymous));
    let supports_username = tokens
        .iter()
        .any(|t| matches!(t.token_type, UserTokenType::UserName));
    let supports_certificate = tokens
        .iter()
        .any(|t| matches!(t.token_type, UserTokenType::Certificate));

    EndpointInfo {
        endpoint_url: ep.endpoint_url.to_string(),
        security_policy: policy_short,
        security_policy_uri: policy_uri,
        security_mode: message_mode_to_security_mode(ep.security_mode),
        security_level: ep.security_level,
        supports_anonymous,
        supports_username,
        supports_certificate,
    }
}

const ALL_ATTRIBUTES: &[(AttributeId, &str)] = &[
    (AttributeId::AccessLevel, "AccessLevel"),
    (AttributeId::AccessLevelEx, "AccessLevelEx"),
    (AttributeId::AccessRestrictions, "AccessRestrictions"),
    (AttributeId::ArrayDimensions, "ArrayDimensions"),
    (AttributeId::BrowseName, "BrowseName"),
    (AttributeId::ContainsNoLoops, "ContainsNoLoops"),
    (AttributeId::DataType, "DataType"),
    (AttributeId::DataTypeDefinition, "DataTypeDefinition"),
    (AttributeId::Description, "Description"),
    (AttributeId::DisplayName, "DisplayName"),
    (AttributeId::EventNotifier, "EventNotifier"),
    (AttributeId::Executable, "Executable"),
    (AttributeId::Historizing, "Historizing"),
    (AttributeId::InverseName, "InverseName"),
    (AttributeId::IsAbstract, "IsAbstract"),
    (
        AttributeId::MinimumSamplingInterval,
        "MinimumSamplingInterval",
    ),
    (AttributeId::NodeClass, "NodeClass"),
    (AttributeId::NodeId, "NodeId"),
    (AttributeId::RolePermissions, "RolePermissions"),
    (AttributeId::Symmetric, "Symmetric"),
    (AttributeId::UserAccessLevel, "UserAccessLevel"),
    (AttributeId::UserExecutable, "UserExecutable"),
    (AttributeId::UserRolePermissions, "UserRolePermissions"),
    (AttributeId::UserWriteMask, "UserWriteMask"),
    (AttributeId::Value, "Value"),
    (AttributeId::ValueRank, "ValueRank"),
    (AttributeId::WriteMask, "WriteMask"),
];

fn attribute_status_ok(dv: &DataValue) -> bool {
    match dv.status {
        None => dv.value.is_some(),
        Some(s) => s.is_good(),
    }
}

fn format_attribute_value(attr: AttributeId, v: &Variant, session: &Session) -> ValueTree {
    if matches!(attr, AttributeId::NodeClass)
        && let Variant::Int32(i) = v
        && let Ok(nc) = NodeClass::try_from(*i)
    {
        return ValueTree::Leaf(format!("{nc:?}"));
    }
    variant_to_tree(session, v)
}

fn format_data_change(session: &Session, dv: &DataValue) -> (String, String, Option<String>) {
    let value = match dv.value.as_ref() {
        Some(v) => variant_to_tree(session, v).format_inline(),
        None => "<null>".to_string(),
    };
    let status = dv.status.map(|s| s.to_string()).unwrap_or_default();
    let timestamp = dv.source_timestamp.as_ref().map(|t| t.to_string());
    (value, status, timestamp)
}

fn variant_to_tree(session: &Session, v: &Variant) -> ValueTree {
    match v {
        Variant::Empty => ValueTree::Null,
        Variant::Boolean(b) => ValueTree::Leaf(b.to_string()),
        Variant::SByte(n) => ValueTree::Leaf(n.to_string()),
        Variant::Byte(n) => ValueTree::Leaf(n.to_string()),
        Variant::Int16(n) => ValueTree::Leaf(n.to_string()),
        Variant::UInt16(n) => ValueTree::Leaf(n.to_string()),
        Variant::Int32(n) => ValueTree::Leaf(n.to_string()),
        Variant::UInt32(n) => ValueTree::Leaf(n.to_string()),
        Variant::Int64(n) => ValueTree::Leaf(n.to_string()),
        Variant::UInt64(n) => ValueTree::Leaf(n.to_string()),
        Variant::Float(n) => ValueTree::Leaf(n.to_string()),
        Variant::Double(n) => ValueTree::Leaf(n.to_string()),
        Variant::String(s) => ValueTree::Leaf(s.to_string()),
        Variant::DateTime(d) => ValueTree::Leaf(d.to_string()),
        Variant::Guid(g) => ValueTree::Leaf(format!("{g:?}")),
        Variant::StatusCode(s) => ValueTree::Leaf(s.to_string()),
        Variant::ByteString(b) => match b.value.as_ref() {
            Some(bytes) => ValueTree::Leaf(format!("<{} bytes>", bytes.len())),
            None => ValueTree::Null,
        },
        Variant::XmlElement(_) => ValueTree::Leaf("XmlElement(…)".to_string()),
        Variant::QualifiedName(q) => ValueTree::Leaf(q.name.to_string()),
        Variant::LocalizedText(t) => ValueTree::Leaf(t.text.to_string()),
        Variant::NodeId(n) => ValueTree::Leaf(n.to_string()),
        Variant::ExpandedNodeId(n) => ValueTree::Leaf(format!("{n}")),
        Variant::ExtensionObject(obj) => extension_object_to_tree(session, obj),
        Variant::Variant(inner) => variant_to_tree(session, inner),
        Variant::DataValue(_) => ValueTree::Leaf("DataValue(…)".to_string()),
        Variant::DiagnosticInfo(_) => ValueTree::Leaf("DiagnosticInfo(…)".to_string()),
        Variant::Array(arr) => ValueTree::Array(
            arr.values
                .iter()
                .map(|i| variant_to_tree(session, i))
                .collect(),
        ),
    }
}

fn extension_object_to_tree(session: &Session, obj: &opcua::types::ExtensionObject) -> ValueTree {
    if obj.inner_as::<DynamicStructure>().is_none() {
        let label = obj
            .type_name()
            .map(|n| format!("ExtensionObject ({n})"))
            .unwrap_or_else(|| "ExtensionObject".to_string());
        return ValueTree::Leaf(label);
    }
    match dynamic_struct_to_tree(session, obj) {
        Some(tree) => tree,
        None => ValueTree::Leaf("ExtensionObject (decode failed)".to_string()),
    }
}

fn dynamic_struct_to_tree(
    session: &Session,
    obj: &opcua::types::ExtensionObject,
) -> Option<ValueTree> {
    let ds = obj.inner_as::<DynamicStructure>()?;
    let ctx_owned = session.context();
    let ctx_guard = ctx_owned.read();
    let ctx = ctx_guard.context();
    let mut buf = Vec::new();
    {
        let writer_ref: &mut dyn std::io::Write = &mut buf;
        let mut writer = JsonStreamWriter::new(writer_ref);
        ds.encode(&mut writer, &ctx).ok()?;
        writer.finish_document().ok()?;
    }
    let json: serde_json::Value = serde_json::from_slice(&buf).ok()?;
    Some(json_to_tree(&json))
}

fn json_to_tree(v: &serde_json::Value) -> ValueTree {
    match v {
        serde_json::Value::Null => ValueTree::Null,
        serde_json::Value::Bool(b) => ValueTree::Leaf(b.to_string()),
        serde_json::Value::Number(n) => ValueTree::Leaf(n.to_string()),
        serde_json::Value::String(s) => ValueTree::Leaf(s.clone()),
        serde_json::Value::Array(arr) => ValueTree::Array(arr.iter().map(json_to_tree).collect()),
        serde_json::Value::Object(map) => ValueTree::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), json_to_tree(v)))
                .collect(),
        ),
    }
}

async fn find_child_by_browse_name(
    session: &Session,
    parent: &NodeId,
    target: &QualifiedName,
) -> Result<Option<NodeId>> {
    let desc = browse_hierarchical(parent.clone());
    for r in browse_all(session, desc).await? {
        if is_excluded_tree_reference(&r.reference_type_id) {
            continue;
        }
        if r.browse_name.namespace_index == target.namespace_index
            && r.browse_name.name.as_ref() == target.name.as_ref()
        {
            return Ok(Some(r.node_id.node_id));
        }
    }
    Ok(None)
}

/// Parse one path segment as a QualifiedName.
///
/// Accepted forms: `Name` (namespace 0), `N:Name` (namespace N — what
/// `browse_path` emits), `ns=N:Name` (explicit prefix). Reserved characters
/// inside the name are `&`-escaped as in `browse_path` output.
fn parse_qualified_name(segment: &str) -> QualifiedName {
    let body = segment.strip_prefix("ns=").unwrap_or(segment);
    match split_namespace_prefix(body) {
        Some((ns, rest)) => QualifiedName::new(ns, unescape_browse_name(rest)),
        None => QualifiedName::new(0, unescape_browse_name(segment)),
    }
}

fn split_namespace_prefix(segment: &str) -> Option<(u16, &str)> {
    let mut chars = segment.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '&' => {
                chars.next();
            }
            ':' => {
                return segment[..i]
                    .parse::<u16>()
                    .ok()
                    .map(|ns| (ns, &segment[i + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn split_path_segments(text: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '&' => {
                current.push(c);
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            '/' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn unescape_browse_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '&' {
            if let Some(escaped) = chars.next() {
                out.push(escaped);
            }
        } else {
            out.push(c);
        }
    }
    out
}

async fn register_dynamic_type_loader(session: &Session) -> Result<()> {
    let type_tree = DataTypeTreeBuilder::new(|_| true)
        .build(session)
        .await
        .map_err(|e| anyhow!("DataTypeTreeBuilder failed: {e}"))?;
    let loader: Arc<dyn TypeLoader> = Arc::new(DynamicTypeLoader::new(Arc::new(type_tree)));
    session.add_type_loader(loader);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(ns: u16, name: &str) -> String {
        format!("/{}", format_path_segment(ns, name))
    }

    #[test]
    fn path_segments_round_trip_reserved_characters() {
        let names = [
            (0, "Objects"),
            (2, "Line/1"),
            (3, "a:b"),
            (4, "x&y"),
            (0, "v.1#2"),
        ];
        let path: String = names.iter().map(|(ns, n)| segment(*ns, n)).collect();
        let segments = split_path_segments(&path);
        assert_eq!(segments.len(), names.len());
        for (seg, (ns, name)) in segments.iter().zip(names) {
            let q = parse_qualified_name(seg);
            assert_eq!(q.namespace_index, ns, "{seg}");
            assert_eq!(q.name.as_ref(), name, "{seg}");
        }
    }

    #[tokio::test]
    async fn discovery_against_closed_port_fails_promptly() {
        let client = UaClient::new();
        let started = std::time::Instant::now();
        let result = client.discover_endpoints("opc.tcp://127.0.0.1:1").await;
        assert!(result.is_err());
        assert!(started.elapsed() < DISCOVERY_TIMEOUT + Duration::from_secs(2));
    }

    #[test]
    fn parse_qualified_name_accepts_explicit_and_plain_forms() {
        let q = parse_qualified_name("ns=5:Foo");
        assert_eq!((q.namespace_index, q.name.as_ref()), (5, "Foo"));
        let q = parse_qualified_name("Foo:Bar");
        assert_eq!((q.namespace_index, q.name.as_ref()), (0, "Foo:Bar"));
        let q = parse_qualified_name("Plain");
        assert_eq!((q.namespace_index, q.name.as_ref()), (0, "Plain"));
    }

    fn ns0(id: DataTypeId) -> NodeId {
        NodeId::new(0, id as u32)
    }

    #[test]
    fn parse_variant_scalars() {
        assert_eq!(
            parse_variant(" 42 ", &ns0(DataTypeId::Int32), -1),
            Ok(Variant::Int32(42))
        );
        assert_eq!(
            parse_variant("true", &ns0(DataTypeId::Boolean), -1),
            Ok(Variant::Boolean(true))
        );
        assert_eq!(
            parse_variant("2.5", &ns0(DataTypeId::Double), -1),
            Ok(Variant::Double(2.5))
        );
        assert_eq!(
            parse_variant("", &ns0(DataTypeId::String), -1),
            Ok(Variant::String(UAString::from("")))
        );
        assert_eq!(
            parse_variant("ns=2;s=Tag", &ns0(DataTypeId::NodeId), -1),
            Ok(Variant::NodeId(Box::new(NodeId::new(2, "Tag"))))
        );
    }

    #[test]
    fn parse_variant_rejects_bad_input() {
        assert!(parse_variant("abc", &ns0(DataTypeId::Int32), -1).is_err());
        assert!(parse_variant("300", &ns0(DataTypeId::Byte), -1).is_err());
        assert!(parse_variant("", &ns0(DataTypeId::Int32), -1).is_err());
        assert!(parse_variant("1", &NodeId::new(3, 7u32), -1).is_err());
        assert!(parse_variant("1", &ns0(DataTypeId::DateTime), -1).is_err());
    }

    #[test]
    fn parse_variant_arrays() {
        let expected = Array::new(
            VariantScalarTypeId::Int32,
            vec![Variant::Int32(1), Variant::Int32(2), Variant::Int32(3)],
        )
        .unwrap();
        for input in ["[1, 2, 3]", "1,2,3", " [ 1 ,2, 3 ] "] {
            assert_eq!(
                parse_variant(input, &ns0(DataTypeId::Int32), 1),
                Ok(Variant::Array(Box::new(expected.clone()))),
                "{input}"
            );
        }
        let empty = parse_variant("[]", &ns0(DataTypeId::UInt16), 1).unwrap();
        assert!(matches!(empty, Variant::Array(a) if a.values.is_empty()));
        let err = parse_variant("1,x,3", &ns0(DataTypeId::Int32), 1).unwrap_err();
        assert!(err.starts_with("item 1:"), "{err}");
    }

    #[test]
    fn parse_attribute_value_fixed_types() {
        assert_eq!(
            parse_attribute_value(&AttrSpec::Boolean, " false "),
            Ok(Variant::Boolean(false))
        );
        assert_eq!(
            parse_attribute_value(&AttrSpec::UInt32, "7"),
            Ok(Variant::UInt32(7))
        );
        assert_eq!(
            parse_attribute_value(&AttrSpec::LocalizedText, "Hello"),
            Ok(Variant::LocalizedText(Box::new(LocalizedText::from(
                "Hello"
            ))))
        );
        assert_eq!(
            parse_attribute_value(&AttrSpec::QualifiedName, "2:Foo"),
            Ok(Variant::QualifiedName(Box::new(QualifiedName::new(
                2, "Foo"
            ))))
        );
        assert!(parse_attribute_value(&AttrSpec::Byte, "-1").is_err());
        let value_spec = AttrSpec::Value {
            data_type: ns0(DataTypeId::Float),
            value_rank: -1,
        };
        assert_eq!(
            parse_attribute_value(&value_spec, "1.5"),
            Ok(Variant::Float(1.5))
        );
    }

    #[test]
    fn escape_browse_name_marks_reserved_characters_only() {
        assert_eq!(escape_browse_name("Plain_1"), "Plain_1");
        assert_eq!(escape_browse_name("a/b:c&d"), "a&/b&:c&&d");
        assert_eq!(unescape_browse_name("a&/b&:c&&d"), "a/b:c&d");
    }
}
