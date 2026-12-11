use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

/// How tool call cards should be displayed by default in the agent panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallDisplay {
    /// Tool call cards expand while the tool is running, then auto-collapse
    /// when it finishes. Users can re-expand after collapse.
    Auto,
    /// Tool call cards expand with a height constraint, following the latest
    /// output while the tool is running, then remain in their constrained
    /// state when it finishes. Users can click to fully expand or collapse.
    Preview,
    /// Tool call cards are always fully expanded by default (no height constraint).
    AlwaysExpanded,
    /// Tool call cards are always collapsed by default.
    AlwaysCollapsed,
}

/// How each kind of tool call card should be displayed by default in the
/// agent panel. Subagent cards are not affected.
#[with_fallible_options]
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom, Debug, Default)]
pub struct ToolCallDisplaySettingsContent {
    /// Cards of tool calls that edit files and show a diff.
    ///
    /// Default: unset, which follows `expand_edit_card`.
    pub edit: Option<ToolCallDisplay>,
    /// Cards of tool calls that run a terminal command.
    ///
    /// Default: unset, which follows `expand_terminal_card`.
    pub terminal: Option<ToolCallDisplay>,
    /// Cards of all other tool calls, such as reading files, searching, or MCP tools.
    ///
    /// Default: unset, which keeps them collapsed unless they wait for confirmation.
    pub other: Option<ToolCallDisplay>,
}
