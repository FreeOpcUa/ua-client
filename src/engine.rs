use std::sync::Arc;

use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use opcua::types::NodeId;

use crate::client::{UaClient, parse_attribute_value, parse_variant};
use crate::messages::{UiAction, UiUpdate};
use crate::model::{AppModel, AttributeEditState, ConnectionState, DetailTab, MethodCallState};
use crate::types::{AuthSpec, EndpointInfo, SubscriptionRow};

#[derive(Debug, Clone, Copy)]
pub enum FilePickTarget {
    CertPath,
    KeyPath,
}

pub trait FrontendCtx: Clone + Send + Sync + 'static {
    fn request_repaint(&self);
    fn set_clipboard(&self, text: &str);
    fn pick_file(
        &self,
        rt: &Runtime,
        update_tx: &mpsc::UnboundedSender<UiUpdate>,
        target: FilePickTarget,
        title: &str,
        default_dir: &str,
    );
}

pub struct Engine {
    pub model: AppModel,
    pub client: Arc<UaClient>,
    pub rt: Runtime,
    pub update_tx: mpsc::UnboundedSender<UiUpdate>,
}

impl Engine {
    pub fn new(
        rt: Runtime,
        log_rx: mpsc::UnboundedReceiver<UiUpdate>,
    ) -> (Self, mpsc::UnboundedReceiver<UiUpdate>) {
        let (update_tx, update_rx) = mpsc::unbounded_channel();
        forward_logs(log_rx, update_tx.clone());
        let engine = Self {
            model: AppModel::default(),
            client: Arc::new(UaClient::new()),
            rt,
            update_tx,
        };
        (engine, update_rx)
    }

    pub fn apply_update<C: FrontendCtx>(&mut self, ctx: &C, update: UiUpdate) {
        match update {
            UiUpdate::ConnectStarted => self.model.connection = ConnectionState::Connecting,
            UiUpdate::ConnectFinished(Ok(())) => {
                self.model.connection = ConnectionState::Connected;
                self.model.record_successful_connection();
                tracing::info!("connected to {}", self.model.endpoint_url);
                let saved = self
                    .model
                    .last_selection_paths
                    .get(&self.model.endpoint_url)
                    .cloned();
                match saved {
                    Some(path) if !path.is_empty() => {
                        tracing::info!("restoring previous selection ({} ancestors)", path.len());
                        self.spawn_restore_selection(ctx, path);
                    }
                    _ => {
                        let root = self.model.root_node.clone();
                        self.ensure_expanded(ctx, root);
                    }
                }
            }
            UiUpdate::ConnectFinished(Err(e)) => {
                self.model.connection = ConnectionState::Disconnected;
                tracing::error!("connect failed: {e}");
            }
            UiUpdate::ConnectionLost => {
                self.model.connection = ConnectionState::Reconnecting;
                tracing::warn!("connection lost — reconnecting…");
            }
            UiUpdate::Reconnected { fresh } => {
                if self.model.connection == ConnectionState::Reconnecting {
                    self.model.connection = ConnectionState::Connected;
                    tracing::info!("reconnected to {}", self.model.endpoint_url);
                    if let Some(node) = self.model.selected.clone() {
                        self.spawn_node_summary(ctx, node);
                    }
                    if fresh {
                        self.resubscribe_all(ctx);
                    }
                }
            }
            UiUpdate::ReconnectFailed(e) => tracing::debug!("reconnect attempt failed: {e}"),
            UiUpdate::DisconnectStarted => self.model.connection = ConnectionState::Disconnecting,
            UiUpdate::DisconnectFinished => {
                self.model.connection = ConnectionState::Disconnected;
                self.model.reset_session_state();
                tracing::info!("disconnected");
            }
            UiUpdate::ChildrenLoaded { parent, children } => {
                self.model.tree.loading.remove(&parent);
                match children {
                    Ok(c) => {
                        self.model.tree.children.insert(parent.clone(), c);
                        self.model.tree.expanded.insert(parent);
                    }
                    Err(e) => tracing::error!("browse {parent} failed: {e}"),
                }
            }
            UiUpdate::SummaryLoaded { node, summary } => {
                if self.model.selected.as_ref() == Some(&node) {
                    match summary {
                        Ok(s) => {
                            self.model.node_summary = Some(s);
                            self.model.summary_error = None;
                        }
                        Err(e) => {
                            tracing::error!("read summary {node} failed: {e}");
                            self.model.summary_error = Some(e);
                        }
                    }
                }
            }
            UiUpdate::ReferencesLoaded { node, refs } => {
                if self.model.selected.as_ref() == Some(&node) {
                    self.model.references_loading = false;
                    match refs {
                        Ok(rs) => {
                            self.model.references = Some(rs);
                            self.model.references_error = None;
                        }
                        Err(e) => {
                            tracing::error!("browse refs {node} failed: {e}");
                            self.model.references_error = Some(e);
                        }
                    }
                }
            }
            UiUpdate::SelectionPathResolved { url, path } => {
                self.model.last_selection_paths.insert(url, path);
            }
            UiUpdate::RestoreSelection(node) => {
                self.model.selected = Some(node.clone());
                self.spawn_node_summary(ctx, node.clone());
                if self.model.active_tab == DetailTab::References {
                    self.spawn_browse_references(ctx, node);
                }
            }
            UiUpdate::PathReady { node, path } => match path {
                Ok(p) => {
                    ctx.set_clipboard(&p);
                    tracing::info!("copied path: {p}");
                }
                Err(e) => tracing::error!("path for {node} failed: {e}"),
            },
            UiUpdate::CertPathPicked(p) => self.model.auth_cert_path = p,
            UiUpdate::KeyPathPicked(p) => self.model.auth_key_path = p,
            UiUpdate::FilePickerClosed => self.model.file_picker_open = false,
            UiUpdate::EndpointsDiscovered { url, result } => {
                if url != self.model.endpoint_url {
                    tracing::debug!("dropping endpoints result for stale url {url}");
                } else {
                    self.model.endpoints_loading = false;
                    match result {
                        Ok(eps) => {
                            tracing::info!("discovered {} endpoint(s)", eps.len());
                            self.model.discovered_endpoints = Some(eps);
                            self.select_first_matching_endpoint();
                        }
                        Err(e) => {
                            tracing::error!("endpoint discovery failed: {e}");
                            self.model.endpoints_dialog_open = false;
                            self.model.endpoints_error =
                                Some(format!("No OPC UA server reachable at {url}\n\n{e}"));
                        }
                    }
                }
            }
            UiUpdate::MethodSignatureLoaded { node, result } => {
                if !self.method_call_targets(&node) {
                    return;
                }
                match result {
                    Ok(signature) => {
                        let n_inputs = signature.inputs.len();
                        self.model.method_call = Some(MethodCallState::Inputs {
                            node,
                            signature,
                            edited: vec![String::new(); n_inputs],
                            field_errors: vec![None; n_inputs],
                            call_error: None,
                        });
                    }
                    Err(error) => {
                        tracing::error!("read method signature {node} failed: {error}");
                        self.model.method_call = Some(MethodCallState::Failed { node, error });
                    }
                }
            }
            UiUpdate::MethodCallFinished { node, result } => {
                let Some(MethodCallState::Calling {
                    node,
                    signature,
                    edited,
                }) = self.model.method_call.take_if(
                    |s| matches!(s, MethodCallState::Calling { node: n, .. } if *n == node),
                )
                else {
                    return;
                };
                match result {
                    Ok(outcome) => {
                        self.model.method_call = Some(MethodCallState::Result {
                            node,
                            signature,
                            edited,
                            outcome,
                        });
                    }
                    Err(error) => {
                        tracing::error!("call method {node} failed: {error}");
                        let n_inputs = signature.inputs.len();
                        self.model.method_call = Some(MethodCallState::Inputs {
                            node,
                            signature,
                            edited,
                            field_errors: vec![None; n_inputs],
                            call_error: Some(error),
                        });
                    }
                }
            }
            UiUpdate::SubscribeFinished { node, result } => match result {
                Ok(display_name) => {
                    self.model.subscribing.remove(&node);
                    if !self.model.subscriptions.iter().any(|r| r.node_id == node) {
                        self.model.subscriptions.push(SubscriptionRow {
                            node_id: node,
                            display_name,
                            value: "<pending>".to_string(),
                            status: String::new(),
                            timestamp: None,
                        });
                    }
                }
                Err(e) => {
                    self.model.subscribing.remove(&node);
                    self.model.subscriptions.retain(|r| r.node_id != node);
                    tracing::error!("subscribe {node} failed: {e}");
                }
            },
            UiUpdate::UnsubscribeFinished { node, result } => {
                self.model.subscribing.remove(&node);
                self.model.subscriptions.retain(|r| r.node_id != node);
                if let Err(e) = result {
                    tracing::error!("unsubscribe {node} failed: {e}");
                }
            }
            UiUpdate::DataChange {
                node,
                value,
                status,
                timestamp,
            } => {
                if let Some(row) = self
                    .model
                    .subscriptions
                    .iter_mut()
                    .find(|r| r.node_id == node)
                {
                    row.value = value;
                    row.status = status;
                    row.timestamp = timestamp;
                }
            }
            UiUpdate::AttributeEditTargetLoaded {
                node,
                attr_name,
                result,
            } => {
                if !self.attr_edit_targets(&node, &attr_name) {
                    return;
                }
                match result {
                    Ok(target) => {
                        let edited = target.current_value.clone();
                        self.model.attr_edit = Some(AttributeEditState::Inputs {
                            node,
                            attr_name,
                            target,
                            edited,
                            field_error: None,
                            write_error: None,
                        });
                    }
                    Err(error) => {
                        tracing::error!("read write target {node} {attr_name} failed: {error}");
                        self.model.attr_edit = Some(AttributeEditState::Failed {
                            node,
                            attr_name,
                            error,
                        });
                    }
                }
            }
            UiUpdate::AttributeWriteFinished {
                node,
                attr_name,
                result,
            } => {
                let Some(AttributeEditState::Writing {
                    node,
                    attr_name,
                    target,
                    edited,
                }) = self.model.attr_edit.take_if(|s| {
                    matches!(
                        s,
                        AttributeEditState::Writing { node: n, attr_name: a, .. }
                            if *n == node && *a == attr_name
                    )
                })
                else {
                    return;
                };
                match result {
                    Ok(()) => self.spawn_node_summary(ctx, node),
                    Err(error) => {
                        tracing::error!("write {node} {attr_name} failed: {error}");
                        self.model.attr_edit = Some(AttributeEditState::Inputs {
                            node,
                            attr_name,
                            target,
                            edited,
                            field_error: None,
                            write_error: Some(error),
                        });
                    }
                }
            }
            UiUpdate::Log(line) => self.model.push_log(line),
        }
    }

    fn attr_edit_targets(&self, node: &NodeId, attr_name: &str) -> bool {
        self.model
            .attr_edit
            .as_ref()
            .is_some_and(|s| s.node() == node && s.attr_name() == attr_name)
    }

    fn method_call_targets(&self, node: &NodeId) -> bool {
        self.model
            .method_call
            .as_ref()
            .is_some_and(|s| s.node() == node)
    }

    pub fn dispatch<C: FrontendCtx>(&mut self, ctx: &C, action: UiAction) {
        match action {
            UiAction::EndpointEdited(s) => {
                if s != self.model.endpoint_url {
                    self.model.endpoint_url = s;
                    self.model.discovered_endpoints = None;
                    self.model.selected_endpoint = None;
                    self.model.endpoints_loading = false;
                    self.model.apply_saved_connection_prefs();
                }
            }
            UiAction::TabSelected(t) => {
                self.model.active_tab = t;
                if t == DetailTab::References
                    && let Some(node) = self.model.selected.clone()
                    && self.model.references.is_none()
                    && !self.model.references_loading
                {
                    self.spawn_browse_references(ctx, node);
                }
            }
            UiAction::ConnectClicked => match self.model.selected_endpoint.as_ref() {
                Some(ep) => {
                    tracing::info!(
                        "connecting with {} / {}",
                        ep.security_policy,
                        ep.security_mode.label()
                    );
                    self.spawn_connect(ctx);
                }
                None => {
                    tracing::info!("no endpoint selected; opening picker");
                    self.open_endpoint_picker(ctx);
                }
            },
            UiAction::DisconnectClicked => self.spawn_disconnect(ctx),
            UiAction::NodeToggleExpand(n) => self.toggle_expand(ctx, n),
            UiAction::NodeSelected(n) => self.select_node(ctx, n),
            UiAction::ClearSelection => {
                self.model.selected = None;
                self.model.node_summary = None;
                self.model.references = None;
                self.model.references_loading = false;
                self.clear_read_errors();
            }
            UiAction::RefreshClicked => {
                if let Some(node) = self.model.selected.clone() {
                    self.clear_read_errors();
                    self.spawn_node_summary(ctx, node.clone());
                    if self.model.active_tab == DetailTab::References {
                        self.spawn_browse_references(ctx, node);
                    }
                }
            }
            UiAction::OpenEndpointPicker => {
                self.open_endpoint_picker(ctx);
            }
            UiAction::CloseEndpointPicker => {
                self.model.endpoints_dialog_open = false;
            }
            UiAction::DismissEndpointError => {
                self.model.endpoints_error = None;
            }
            UiAction::ForceRefreshEndpoints => {
                if !self.model.endpoints_loading {
                    self.spawn_discover_endpoints(ctx);
                }
            }
            UiAction::SelectEndpoint(ep) => {
                self.model.selected_endpoint = Some(ep);
            }
            UiAction::ClearSelectedEndpoint => {
                self.model.selected_endpoint = None;
            }
            UiAction::SetAuthMode(mode) => self.model.auth_mode = mode,
            UiAction::SetEndpointModeFilter(mode) => {
                self.model.endpoint_mode_filter = mode;
                self.select_first_matching_endpoint();
            }
            UiAction::AuthUsernameEdited(s) => self.model.auth_username = s,
            UiAction::AuthPasswordEdited(s) => self.model.auth_password = s,
            UiAction::AuthCertPathEdited(s) => self.model.auth_cert_path = s,
            UiAction::AuthKeyPathEdited(s) => self.model.auth_key_path = s,
            UiAction::PickAuthCertPath => {
                if !self.model.file_picker_open {
                    self.model.file_picker_open = true;
                    let default_dir = self.model.auth_cert_path.clone();
                    ctx.pick_file(
                        &self.rt,
                        &self.update_tx,
                        FilePickTarget::CertPath,
                        "Pick client certificate",
                        &default_dir,
                    );
                }
            }
            UiAction::PickAuthKeyPath => {
                if !self.model.file_picker_open {
                    self.model.file_picker_open = true;
                    let default_dir = self.model.auth_key_path.clone();
                    ctx.pick_file(
                        &self.rt,
                        &self.update_tx,
                        FilePickTarget::KeyPath,
                        "Pick private key",
                        &default_dir,
                    );
                }
            }
            UiAction::CopyPath(node) => self.spawn_browse_path(ctx, node),
            UiAction::CopyNodeId(node) => {
                let text = node.to_string();
                ctx.set_clipboard(&text);
                tracing::info!("copied node id: {text}");
            }
            UiAction::CopyNodeValue => {
                let Some(summary) = self.model.node_summary.as_ref() else {
                    tracing::warn!("no node summary loaded; nothing to copy");
                    return;
                };
                match summary.attributes.iter().find(|a| a.name == "Value") {
                    Some(attr) => {
                        let text = attr.value.format_multiline();
                        ctx.set_clipboard(&text);
                        tracing::info!("copied value of {}", summary.node_id);
                    }
                    None => {
                        tracing::warn!("selected node {} has no Value attribute", summary.node_id)
                    }
                }
            }
            UiAction::ConfirmConnect => {
                if self.model.endpoints_loading {
                    tracing::warn!("endpoint discovery still running; wait before connecting");
                } else if self.model.selected_endpoint.is_some() {
                    self.model.endpoints_dialog_open = false;
                    self.spawn_connect(ctx);
                } else {
                    tracing::warn!("ConfirmConnect with no endpoint selected");
                }
            }
            UiAction::OpenMethodCall(node) => self.open_method_call(ctx, node),
            UiAction::CloseMethodCall => {
                self.model.method_call = None;
            }
            UiAction::MethodArgEdited { index, value } => match self.model.method_call.as_mut() {
                Some(MethodCallState::Inputs {
                    edited,
                    call_error,
                    field_errors,
                    ..
                }) => {
                    if let Some(slot) = edited.get_mut(index) {
                        *slot = value;
                        *call_error = None;
                        if let Some(err_slot) = field_errors.get_mut(index) {
                            *err_slot = None;
                        }
                    }
                }
                Some(MethodCallState::Result { edited, .. }) => {
                    if let Some(slot) = edited.get_mut(index) {
                        *slot = value;
                    }
                }
                _ => {}
            },
            UiAction::CallMethodConfirmed => self.confirm_method_call(ctx),
            UiAction::Subscribe(node) => {
                if self.model.subscribing.insert(node.clone()) {
                    self.spawn_subscribe(ctx, node);
                }
            }
            UiAction::Unsubscribe(node) => {
                if self.model.subscribing.insert(node.clone()) {
                    self.spawn_unsubscribe(ctx, node);
                }
            }
            UiAction::OpenAttributeEdit { node, attr_name } => {
                self.open_attribute_edit(ctx, node, attr_name);
            }
            UiAction::CloseAttributeEdit => {
                self.model.attr_edit = None;
            }
            UiAction::AttributeValueEdited(s) => {
                if let Some(AttributeEditState::Inputs {
                    edited,
                    field_error,
                    write_error,
                    ..
                }) = self.model.attr_edit.as_mut()
                {
                    *edited = s;
                    *field_error = None;
                    *write_error = None;
                }
            }
            UiAction::ConfirmAttributeEdit => self.confirm_attribute_edit(ctx),
        }
    }

    fn open_attribute_edit<C: FrontendCtx>(&mut self, ctx: &C, node: NodeId, attr_name: String) {
        self.model.attr_edit = Some(AttributeEditState::Loading {
            node: node.clone(),
            attr_name: attr_name.clone(),
        });
        self.spawn_read_write_target(ctx, node, attr_name);
    }

    fn confirm_attribute_edit<C: FrontendCtx>(&mut self, ctx: &C) {
        let Some(AttributeEditState::Inputs {
            node,
            attr_name,
            target,
            edited,
            ..
        }) = self.model.attr_edit.as_ref()
        else {
            return;
        };
        let value = match parse_attribute_value(&target.spec, edited) {
            Ok(v) => v,
            Err(e) => {
                if let Some(AttributeEditState::Inputs { field_error, .. }) =
                    self.model.attr_edit.as_mut()
                {
                    *field_error = Some(e);
                }
                return;
            }
        };
        let node = node.clone();
        let attr_name = attr_name.clone();
        let target = target.clone();
        let edited = edited.clone();
        self.model.attr_edit = Some(AttributeEditState::Writing {
            node: node.clone(),
            attr_name: attr_name.clone(),
            target,
            edited,
        });
        self.spawn_write_attribute(ctx, node, attr_name, value);
    }

    fn spawn_read_write_target<C: FrontendCtx>(&self, ctx: &C, node: NodeId, attr_name: String) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = client
                .read_write_target(&node, &attr_name)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::AttributeEditTargetLoaded {
                node,
                attr_name,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn spawn_write_attribute<C: FrontendCtx>(
        &self,
        ctx: &C,
        node: NodeId,
        attr_name: String,
        value: opcua::types::Variant,
    ) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = client
                .write_attribute(&node, &attr_name, value)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::AttributeWriteFinished {
                node,
                attr_name,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn open_method_call<C: FrontendCtx>(&mut self, ctx: &C, node: NodeId) {
        self.model.method_call = Some(MethodCallState::Loading { node: node.clone() });
        self.spawn_method_signature(ctx, node);
    }

    fn confirm_method_call<C: FrontendCtx>(&mut self, ctx: &C) {
        let (node, signature, edited) = match self.model.method_call.as_ref() {
            Some(MethodCallState::Inputs {
                node,
                signature,
                edited,
                ..
            })
            | Some(MethodCallState::Result {
                node,
                signature,
                edited,
                ..
            }) => (node.clone(), signature.clone(), edited.clone()),
            _ => return,
        };

        let mut variants = Vec::with_capacity(signature.inputs.len());
        let mut field_errors = vec![None; signature.inputs.len()];
        let mut any_error = false;
        for (i, arg) in signature.inputs.iter().enumerate() {
            let s = edited.get(i).cloned().unwrap_or_default();
            match parse_variant(&s, &arg.data_type, arg.value_rank) {
                Ok(v) => variants.push(v),
                Err(e) => {
                    field_errors[i] = Some(e);
                    any_error = true;
                }
            }
        }
        if any_error {
            self.model.method_call = Some(MethodCallState::Inputs {
                node,
                signature,
                edited,
                field_errors,
                call_error: None,
            });
            return;
        }

        let parent = signature.parent_object.clone();
        let method = signature.method_node.clone();
        self.model.method_call = Some(MethodCallState::Calling {
            node: node.clone(),
            signature,
            edited,
        });
        self.spawn_method_call(ctx, parent, method, variants, node);
    }

    fn spawn_method_signature<C: FrontendCtx>(&self, ctx: &C, node: NodeId) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = client
                .read_method_signature(&node)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::MethodSignatureLoaded { node, result });
            ctx.request_repaint();
        });
    }

    fn spawn_method_call<C: FrontendCtx>(
        &self,
        ctx: &C,
        parent: NodeId,
        method: NodeId,
        inputs: Vec<opcua::types::Variant>,
        node: NodeId,
    ) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = client
                .call_method(&parent, &method, inputs)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::MethodCallFinished { node, result });
            ctx.request_repaint();
        });
    }

    fn toggle_expand<C: FrontendCtx>(&mut self, ctx: &C, node: NodeId) {
        if self.model.tree.expanded.contains(&node) {
            self.model.tree.expanded.remove(&node);
        } else if self.model.tree.children.contains_key(&node) {
            self.model.tree.expanded.insert(node);
        } else if !self.model.tree.loading.contains(&node) {
            self.model.tree.loading.insert(node.clone());
            self.spawn_browse_children(ctx, node);
        }
    }

    fn ensure_expanded<C: FrontendCtx>(&mut self, ctx: &C, node: NodeId) {
        if self.model.tree.expanded.contains(&node) {
            return;
        }
        if self.model.tree.children.contains_key(&node) {
            self.model.tree.expanded.insert(node);
        } else if !self.model.tree.loading.contains(&node) {
            self.model.tree.loading.insert(node.clone());
            self.spawn_browse_children(ctx, node);
        }
    }

    fn select_node<C: FrontendCtx>(&mut self, ctx: &C, node: NodeId) {
        self.model.selected = Some(node.clone());
        self.model.node_summary = None;
        self.model.references = None;
        self.model.references_loading = false;
        self.clear_read_errors();
        self.spawn_node_summary(ctx, node.clone());
        if self.model.active_tab == DetailTab::References {
            self.spawn_browse_references(ctx, node.clone());
        }
        self.spawn_resolve_path(ctx, node);
    }

    fn clear_read_errors(&mut self) {
        self.model.summary_error = None;
        self.model.references_error = None;
    }

    fn select_first_matching_endpoint(&mut self) {
        if let Some(eps) = self.model.discovered_endpoints.as_ref() {
            let mut filtered: Vec<&EndpointInfo> = eps
                .iter()
                .filter(|e| e.security_mode == self.model.endpoint_mode_filter)
                .collect();
            filtered.sort_by_key(|b| std::cmp::Reverse(b.security_level));
            self.model.selected_endpoint = filtered.first().map(|&e| e.clone());
        }
    }

    fn open_endpoint_picker<C: FrontendCtx>(&mut self, ctx: &C) {
        self.model.endpoints_dialog_open = true;
        if self.model.discovered_endpoints.is_none() && !self.model.endpoints_loading {
            self.spawn_discover_endpoints(ctx);
        }
    }

    fn spawn_resolve_path<C: FrontendCtx>(&self, ctx: &C, node: NodeId) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let url = self.model.endpoint_url.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            match client.node_path(&node).await {
                Ok(path) => {
                    let _ = tx.send(UiUpdate::SelectionPathResolved { url, path });
                    ctx.request_repaint();
                }
                Err(e) => tracing::debug!("node_path for {node} failed: {e}"),
            }
        });
    }

    pub fn navigate_to_textual_path<C: FrontendCtx>(&self, ctx: &C, path: String) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let target = match client.resolve_browse_path(&path).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("resolve path '{path}' failed: {e}");
                    return;
                }
            };
            match client.node_path(&target).await {
                Ok(chain) => expand_chain_and_select(&client, &tx, chain).await,
                Err(e) => tracing::warn!("node_path for '{path}' failed: {e}"),
            }
            ctx.request_repaint();
        });
    }

    fn spawn_restore_selection<C: FrontendCtx>(&self, ctx: &C, path: Vec<NodeId>) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            expand_chain_and_select(&client, &tx, path).await;
            ctx.request_repaint();
        });
    }

    fn spawn_connect<C: FrontendCtx>(&mut self, ctx: &C) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let url = self.model.endpoint_url.clone();
        let endpoint = self.model.selected_endpoint.clone();
        let auth = AuthSpec {
            mode: self.model.auth_mode,
            username: self.model.auth_username.clone(),
            password: self.model.auth_password.clone(),
            cert_path: self.model.auth_cert_path.clone(),
            key_path: self.model.auth_key_path.clone(),
        };
        let ctx = ctx.clone();
        let _ = tx.send(UiUpdate::ConnectStarted);
        self.rt.spawn(async move {
            let r = client
                .connect(&url, endpoint.as_ref(), &auth, tx.clone())
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::ConnectFinished(r));
            ctx.request_repaint();
        });
    }

    fn spawn_discover_endpoints<C: FrontendCtx>(&mut self, ctx: &C) {
        self.model.endpoints_loading = true;
        self.model.discovered_endpoints = None;
        self.model.endpoints_error = None;
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let url = self.model.endpoint_url.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let r = client
                .discover_endpoints(&url)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::EndpointsDiscovered { url, result: r });
            ctx.request_repaint();
        });
    }

    fn spawn_disconnect<C: FrontendCtx>(&self, ctx: &C) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        let _ = tx.send(UiUpdate::DisconnectStarted);
        self.rt.spawn(async move {
            if let Err(e) = client.disconnect().await {
                tracing::warn!("disconnect: {e}");
            }
            let _ = tx.send(UiUpdate::DisconnectFinished);
            ctx.request_repaint();
        });
    }

    fn spawn_browse_children<C: FrontendCtx>(&self, ctx: &C, node: NodeId) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let r = client
                .browse_children(&node)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::ChildrenLoaded {
                parent: node,
                children: r,
            });
            ctx.request_repaint();
        });
    }

    fn spawn_node_summary<C: FrontendCtx>(&self, ctx: &C, node: NodeId) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let r = client
                .read_node_summary(&node)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::SummaryLoaded { node, summary: r });
            ctx.request_repaint();
        });
    }

    fn spawn_browse_path<C: FrontendCtx>(&self, ctx: &C, node: NodeId) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let r = client.browse_path(&node).await.map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::PathReady { node, path: r });
            ctx.request_repaint();
        });
    }

    fn spawn_subscribe<C: FrontendCtx>(&self, ctx: &C, node: NodeId) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        let data_tx = self.update_tx.clone();
        self.rt.spawn(async move {
            let result = client
                .subscribe(node.clone(), data_tx)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::SubscribeFinished { node, result });
            ctx.request_repaint();
        });
    }

    fn resubscribe_all<C: FrontendCtx>(&mut self, ctx: &C) {
        let nodes: Vec<NodeId> = self
            .model
            .subscriptions
            .iter()
            .map(|r| r.node_id.clone())
            .collect();
        if nodes.is_empty() {
            return;
        }
        for node in &nodes {
            self.model.subscribing.insert(node.clone());
        }
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let data_tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            client.reset_subscription_state().await;
            for node in nodes {
                let result = client
                    .subscribe(node.clone(), data_tx.clone())
                    .await
                    .map_err(|e| e.to_string());
                let _ = tx.send(UiUpdate::SubscribeFinished { node, result });
            }
            ctx.request_repaint();
        });
    }

    fn spawn_unsubscribe<C: FrontendCtx>(&self, ctx: &C, node: NodeId) {
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = client.unsubscribe(&node).await.map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::UnsubscribeFinished { node, result });
            ctx.request_repaint();
        });
    }

    fn spawn_browse_references<C: FrontendCtx>(&mut self, ctx: &C, node: NodeId) {
        self.model.references_loading = true;
        let client = self.client.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let r = client
                .browse_references(&node)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(UiUpdate::ReferencesLoaded { node, refs: r });
            ctx.request_repaint();
        });
    }
}

async fn expand_chain_and_select(
    client: &UaClient,
    tx: &mpsc::UnboundedSender<UiUpdate>,
    chain: Vec<NodeId>,
) {
    let Some((target, ancestors)) = chain.split_last() else {
        return;
    };
    for parent in ancestors {
        match client.browse_children(parent).await {
            Ok(children) => {
                let _ = tx.send(UiUpdate::ChildrenLoaded {
                    parent: parent.clone(),
                    children: Ok(children),
                });
            }
            Err(e) => {
                tracing::warn!("browse_children({parent}) failed while expanding path: {e}");
                return;
            }
        }
    }
    let _ = tx.send(UiUpdate::RestoreSelection(target.clone()));
}

fn forward_logs(
    mut log_rx: mpsc::UnboundedReceiver<UiUpdate>,
    update_tx: mpsc::UnboundedSender<UiUpdate>,
) {
    std::thread::spawn(move || {
        while let Some(msg) = log_rx.blocking_recv() {
            if update_tx.send(msg).is_err() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[derive(Clone)]
    struct NoCtx;

    impl FrontendCtx for NoCtx {
        fn request_repaint(&self) {}
        fn set_clipboard(&self, _text: &str) {}
        fn pick_file(
            &self,
            _rt: &Runtime,
            _update_tx: &mpsc::UnboundedSender<UiUpdate>,
            _target: FilePickTarget,
            _title: &str,
            _default_dir: &str,
        ) {
        }
    }

    fn next_update(rx: &mut mpsc::UnboundedReceiver<UiUpdate>) -> UiUpdate {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(u) = rx.try_recv() {
                return u;
            }
            assert!(Instant::now() < deadline, "no update within 20s");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn connect_to_unreachable_server_closes_picker_and_reports_error() {
        let rt = Runtime::new().unwrap();
        let (_log_tx, log_rx) = mpsc::unbounded_channel();
        let (mut engine, mut rx) = Engine::new(rt, log_rx);
        engine.model.endpoint_url = "opc.tcp://127.0.0.1:1".to_string();

        engine.dispatch(&NoCtx, UiAction::ConnectClicked);
        assert!(engine.model.endpoints_dialog_open);
        assert!(engine.model.endpoints_loading);

        let update = next_update(&mut rx);
        assert!(matches!(update, UiUpdate::EndpointsDiscovered { .. }));
        engine.apply_update(&NoCtx, update);

        assert!(!engine.model.endpoints_dialog_open);
        assert!(!engine.model.endpoints_loading);
        assert!(engine.model.discovered_endpoints.is_none());
        assert!(engine.model.endpoints_error.is_some());
    }
}
