use clap::Parser;

#[derive(Debug, Default, Parser)]
#[command(
    name = "ua-tui",
    about = "Terminal browser for OPC UA servers",
    after_help = KEY_HELP
)]
pub struct TuiArgs {
    /// OPC UA endpoint URL (e.g. opc.tcp://localhost:4855). Pre-fills the
    /// URL field; you still press Connect to connect.
    #[arg(long, visible_alias = "endpoint", value_name = "URL")]
    pub url: Option<String>,

    /// Browse to this path once you connect. Slash-separated BrowseNames
    /// starting from the address-space root, e.g. /Objects/Server/ServerStatus.
    /// Segments may use 'ns=N:Name' for non-default namespaces.
    #[arg(long, value_name = "PATH")]
    pub path: Option<String>,
}

pub const KEY_HELP: &str = "\
Navigation:
  Tab / Shift+Tab    Move focus between widgets
  Arrows / j / k     Move within the focused widget
  Enter              Select node (and expand/collapse if it has children)
  Esc                Clear selection
  r                  Refresh selected node

Resize (focus-dependent):
  Alt+Left/Right     Tree pane width (when tree focused)
  Alt+Up/Down        Attributes/References split (when attrs or refs focused)
  Alt+Up/Down        Log height (when log focused)

Copy to clipboard (selected node):
  p                  Copy browse path (e.g. /Objects/Server)
  n                  Copy NodeId (e.g. ns=1;i=1234)
  v                  Copy Value attribute

Method:
  c                  Call selected Method (opens input dialog)

Subscriptions:
  s                  Subscribe to selected node (live value in Subscriptions pane)
  Shift+s            Unsubscribe selected node

Attribute editing:
  e                  Edit the attribute under the Attributes pane cursor.
                     Writable: Value, DisplayName, Description, BrowseName,
                     Historizing, Executable, UserExecutable, IsAbstract,
                     Symmetric, ContainsNoLoops, WriteMask, UserWriteMask,
                     AccessLevelEx, AccessLevel, UserAccessLevel,
                     EventNotifier, MinimumSamplingInterval, ValueRank.

Other:
  q / Ctrl+C         Quit (disconnects cleanly first)
  ?                  This help";

#[cfg(test)]
mod tests {
    use super::KEY_HELP;

    const README: &str = include_str!("../../README.md");

    #[test]
    fn readme_documents_every_single_letter_hotkey() {
        let hotkeys = KEY_HELP
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|k| k.len() == 1 && k.chars().all(|c| c.is_ascii_alphabetic() || c == '?'));
        for key in hotkeys {
            assert!(
                README.contains(&format!("| `{key}`")),
                "README keyboard reference lacks hotkey `{key}`"
            );
        }
    }
}
