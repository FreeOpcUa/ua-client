use opcua::types::{NodeClass, NodeId};

#[derive(Debug, Clone)]
pub struct TreeChild {
    pub node_id: NodeId,
    pub browse_name: String,
    pub display_name: String,
    pub node_class: NodeClass,
    pub has_children: bool,
}

#[derive(Debug, Clone)]
pub struct NodeSummary {
    pub node_id: NodeId,
    pub attributes: Vec<NodeAttribute>,
}

#[derive(Debug, Clone)]
pub struct NodeAttribute {
    pub name: String,
    pub value: ValueTree,
}

#[derive(Debug, Clone)]
pub enum ValueTree {
    Null,
    Leaf(String),
    Array(Vec<ValueTree>),
    Object(Vec<(String, ValueTree)>),
}

impl ValueTree {
    pub fn format_inline(&self) -> String {
        use std::fmt::Write as _;
        fn write(v: &ValueTree, out: &mut String) {
            match v {
                ValueTree::Null => out.push_str("<null>"),
                ValueTree::Leaf(s) => out.push_str(s),
                ValueTree::Array(items) => {
                    out.push('[');
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        write(item, out);
                    }
                    out.push(']');
                }
                ValueTree::Object(fields) => {
                    out.push('{');
                    for (i, (k, val)) in fields.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "{k}: ");
                        write(val, out);
                    }
                    out.push('}');
                }
            }
        }
        let mut out = String::new();
        write(self, &mut out);
        out
    }

    pub fn format_multiline(&self) -> String {
        use std::fmt::Write as _;
        fn render(v: &ValueTree, indent: usize, out: &mut String) {
            let pad = "  ".repeat(indent);
            match v {
                ValueTree::Null => {
                    let _ = write!(out, "{pad}<null>");
                }
                ValueTree::Leaf(s) => {
                    let _ = write!(out, "{pad}{s}");
                }
                ValueTree::Array(items) => {
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push('\n');
                        }
                        let _ = write!(out, "{pad}[{i}]");
                        out.push('\n');
                        render(item, indent + 1, out);
                    }
                }
                ValueTree::Object(fields) => {
                    for (i, (k, val)) in fields.iter().enumerate() {
                        if i > 0 {
                            out.push('\n');
                        }
                        let _ = write!(out, "{pad}{k}:");
                        out.push('\n');
                        render(val, indent + 1, out);
                    }
                }
            }
        }
        let mut out = String::new();
        render(self, 0, &mut out);
        out
    }
}

#[derive(Debug, Clone)]
pub struct AuthSpec {
    pub mode: AuthMode,
    pub username: String,
    pub password: String,
    pub cert_path: String,
    pub key_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum AuthMode {
    #[default]
    Anonymous,
    UserName,
    Certificate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SecurityMode {
    #[default]
    None,
    Sign,
    SignAndEncrypt,
}

impl SecurityMode {
    pub fn label(self) -> &'static str {
        match self {
            SecurityMode::None => "None",
            SecurityMode::Sign => "Sign",
            SecurityMode::SignAndEncrypt => "SignAndEncrypt",
        }
    }
}

#[derive(Debug, Clone)]
pub struct EndpointInfo {
    pub endpoint_url: String,
    pub security_policy: String,
    pub security_policy_uri: String,
    pub security_mode: SecurityMode,
    pub security_level: u8,
    pub supports_anonymous: bool,
    pub supports_username: bool,
    pub supports_certificate: bool,
}

#[derive(Debug, Clone)]
pub struct MethodArgument {
    pub name: String,
    pub description: String,
    pub data_type: NodeId,
    pub value_rank: i32,
    pub type_label: String,
}

#[derive(Debug, Clone)]
pub struct MethodSignature {
    pub parent_object: NodeId,
    pub method_node: NodeId,
    pub method_display_name: String,
    pub inputs: Vec<MethodArgument>,
    pub outputs: Vec<MethodArgument>,
}

#[derive(Debug, Clone)]
pub struct MethodCallOutcome {
    pub status: String,
    pub outputs: Vec<ValueTree>,
    pub input_arg_errors: Vec<Option<String>>,
}

#[derive(Debug, Clone)]
pub enum AttrSpec {
    Value { data_type: NodeId, value_rank: i32 },
    LocalizedText,
    QualifiedName,
    Boolean,
    UInt32,
    Byte,
    Double,
    Int32,
}

#[derive(Debug, Clone)]
pub struct WriteTarget {
    pub spec: AttrSpec,
    pub type_label: String,
    pub current_value: String,
}

#[derive(Debug, Clone)]
pub struct SubscriptionRow {
    pub node_id: NodeId,
    pub display_name: String,
    pub value: String,
    pub status: String,
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReferenceRow {
    pub reference_type: String,
    pub is_forward: bool,
    pub target_node_id: NodeId,
    pub target_browse_name: String,
    pub target_display_name: String,
    pub target_node_class: NodeClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ValueTree {
        ValueTree::Object(vec![
            ("a".to_string(), ValueTree::Leaf("1".to_string())),
            (
                "b".to_string(),
                ValueTree::Array(vec![ValueTree::Null, ValueTree::Leaf("x".to_string())]),
            ),
        ])
    }

    #[test]
    fn format_inline_nests_objects_and_arrays() {
        assert_eq!(sample().format_inline(), "{a: 1, b: [<null>, x]}");
        assert_eq!(ValueTree::Null.format_inline(), "<null>");
        assert_eq!(ValueTree::Array(Vec::new()).format_inline(), "[]");
    }

    #[test]
    fn format_multiline_indents_children() {
        let expected = "a:\n  1\nb:\n  [0]\n    <null>\n  [1]\n    x";
        assert_eq!(sample().format_multiline(), expected);
        assert_eq!(ValueTree::Leaf("v".to_string()).format_multiline(), "v");
    }
}
