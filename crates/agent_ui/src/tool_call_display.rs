use acp_thread::{ToolCall, ToolCallContent, ToolCallStatus};
use agent_client_protocol::v2::schema as acp_v2;
use collections::{HashMap, HashSet};
use gpui::{
    AnyElement, App, ElementId, Hsla, InteractiveElement as _, IntoElement as _,
    ParentElement as _, ScrollHandle, StatefulInteractiveElement as _, Styled as _, div,
    linear_color_stop, linear_gradient,
};
use settings::{RegisterSetting, Settings, ToolCallDisplay};

use crate::entry_view_state::EntryViewState;

/// The `agent.tool_call_display` setting. A kind left unset keeps the
/// behavior of `expand_edit_card`, `expand_terminal_card`, or the built-in
/// default for other tool calls.
#[derive(Clone, Copy, Debug, Default, RegisterSetting)]
pub(crate) struct ToolCallDisplaySettings {
    pub(crate) edit: Option<ToolCallDisplay>,
    pub(crate) terminal: Option<ToolCallDisplay>,
    pub(crate) other: Option<ToolCallDisplay>,
}

impl Settings for ToolCallDisplaySettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let Some(display) = content
            .agent
            .as_ref()
            .and_then(|agent| agent.tool_call_display.as_ref())
        else {
            return Self::default();
        };
        Self {
            edit: display.edit,
            terminal: display.terminal,
            other: display.other,
        }
    }
}

impl ToolCallDisplaySettings {
    fn display_for(&self, tool_call: &ToolCall) -> Option<ToolCallDisplay> {
        // Subagent cards embed a whole thread and have their own expansion UX.
        if tool_call.is_subagent() {
            return None;
        }
        // Mirrors how `ThreadView` picks a card layout for the tool call.
        if tool_call.terminals().next().is_some()
            || matches!(tool_call.kind(), acp_v2::ToolKind::Execute)
        {
            self.terminal
        } else if matches!(tool_call.kind(), acp_v2::ToolKind::Edit)
            || tool_call.diffs().next().is_some()
            || tool_call
                .content()
                .iter()
                .any(|content| matches!(content, ToolCallContent::DiffPatch { .. }))
        {
            self.edit
        } else {
            self.other
        }
    }
}

fn is_running(status: ToolCallStatus) -> bool {
    match status {
        ToolCallStatus::Pending
        | ToolCallStatus::WaitingForConfirmation
        | ToolCallStatus::InProgress
        | ToolCallStatus::Paused => true,
        ToolCallStatus::Completed
        | ToolCallStatus::Failed
        | ToolCallStatus::Rejected
        | ToolCallStatus::Canceled => false,
    }
}

struct ManagedToolCall {
    display: ToolCallDisplay,
    was_running: bool,
}

/// Drives the expansion of tool call cards according to
/// [`ToolCallDisplaySettings`], the way `thinking_display` drives thinking
/// blocks.
#[derive(Default)]
pub(crate) struct ToolCallDisplayState {
    managed: HashMap<acp_v2::ToolCallId, ManagedToolCall>,
    /// Once the user expands or collapses a card, it is left alone, so that
    /// e.g. `auto` doesn't collapse a card the user opened on purpose.
    user_toggled: HashSet<acp_v2::ToolCallId>,
    /// Cards shown with `preview`'s height constraint, with the handle used to
    /// follow their latest output.
    constrained: HashMap<acp_v2::ToolCallId, ScrollHandle>,
}

impl ToolCallDisplayState {
    /// Applies the configured display to a tool call when it first shows up,
    /// and collapses `auto` cards once their tool call finishes.
    ///
    /// `is_live` is false when the tool call comes from restored history, which
    /// is never auto-expanded, like thinking blocks.
    pub(crate) fn sync(
        &mut self,
        tool_call: &ToolCall,
        is_live: bool,
        expanded_tool_calls: &mut HashSet<acp_v2::ToolCallId>,
        cx: &App,
    ) {
        let id = &tool_call.id;
        if self.user_toggled.contains(id) {
            return;
        }
        let Some(display) = ToolCallDisplaySettings::get_global(cx).display_for(tool_call) else {
            self.managed.remove(id);
            self.constrained.remove(id);
            return;
        };
        let is_running = is_running(tool_call.status());

        if let Some(managed) = self.managed.get_mut(id)
            && managed.display == display
        {
            if managed.was_running && !is_running && display == ToolCallDisplay::Auto {
                expanded_tool_calls.remove(id);
            }
            managed.was_running = is_running;
            return;
        }

        // A new tool call, or one whose kind (and so display) changed, e.g. when
        // a diff arrives for a tool call that didn't declare itself an edit.
        let expand = match display {
            ToolCallDisplay::Auto => is_running,
            ToolCallDisplay::Preview => is_running || is_live,
            ToolCallDisplay::AlwaysExpanded => true,
            ToolCallDisplay::AlwaysCollapsed => false,
        };
        if expand {
            expanded_tool_calls.insert(id.clone());
        } else {
            expanded_tool_calls.remove(id);
        }
        if expand && display == ToolCallDisplay::Preview {
            self.constrained.entry(id.clone()).or_default();
        } else {
            self.constrained.remove(id);
        }
        self.managed.insert(
            id.clone(),
            ManagedToolCall {
                display,
                was_running: is_running,
            },
        );
    }

    /// Whether the setting decides this tool call's expansion, rather than
    /// `expand_edit_card` or `expand_terminal_card`.
    pub(crate) fn controls(&self, tool_call_id: &acp_v2::ToolCallId) -> bool {
        self.managed.contains_key(tool_call_id) || self.user_toggled.contains(tool_call_id)
    }

    /// Records a user toggle. Returns `true` if the toggle only lifted a
    /// preview's height constraint, so the card must stay expanded.
    pub(crate) fn handle_toggle(
        &mut self,
        tool_call_id: &acp_v2::ToolCallId,
        expanded_tool_calls: &HashSet<acp_v2::ToolCallId>,
    ) -> bool {
        if self.managed.remove(tool_call_id).is_some() {
            self.user_toggled.insert(tool_call_id.clone());
        }
        self.constrained.remove(tool_call_id).is_some()
            && expanded_tool_calls.contains(tool_call_id)
    }
}

/// Caps the content of a card shown with `preview`, following its latest
/// output while the tool call runs. Other content is returned unchanged.
pub(crate) fn constrain_preview_content(
    id: impl Into<ElementId>,
    content: AnyElement,
    tool_call: &ToolCall,
    entry_view_state: &EntryViewState,
    background: Hsla,
) -> AnyElement {
    // Content the user must confirm has to stay fully readable.
    if tool_call.authorization_id().is_some() {
        return content;
    }
    let Some(scroll_handle) = entry_view_state
        .tool_call_display
        .constrained
        .get(&tool_call.id)
    else {
        return content;
    };
    if is_running(tool_call.status()) {
        scroll_handle.scroll_to_bottom();
    }
    let debug_id = format!("tool-call-preview-{}", tool_call.id.0);

    div()
        .relative()
        .child(
            div()
                .id(id)
                .debug_selector(move || debug_id)
                .max_h_64()
                .track_scroll(scroll_handle)
                .overflow_hidden()
                .child(content),
        )
        .child(div().absolute().inset_0().size_full().bg(linear_gradient(
            180.,
            linear_color_stop(background.opacity(0.8), 0.),
            linear_color_stop(background.opacity(0.), 0.1),
        )))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentPanel;
    use crate::conversation_view::{ThreadView, tests::init_test};
    use crate::test_support::{active_session_id, open_thread_with_connection};
    use acp_thread::StubAgentConnection;
    use agent_client_protocol::v1::schema as acp_v1;
    use fs::FakeFs;
    use gpui::{
        AppContext as _, Entity, TestAppContext, UpdateGlobal as _, VisualTestContext, px, size,
    };
    use project::Project;
    use settings::{SettingsStore, ToolCallDisplaySettingsContent};
    use workspace::MultiWorkspace;

    struct TestThread {
        thread_view: Entity<ThreadView>,
        connection: StubAgentConnection,
        session_id: acp_v2::SessionId,
        cx: VisualTestContext,
    }

    impl TestThread {
        async fn new(display: ToolCallDisplaySettingsContent, cx: &mut TestAppContext) -> Self {
            init_test(cx);
            cx.update(|cx| {
                agent::ThreadStore::init_global(cx);
                language_model::LanguageModelRegistry::test(cx);
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |content| {
                        content.agent.get_or_insert_default().tool_call_display = Some(display);
                    });
                });
            });

            let fs = FakeFs::new(cx.executor());
            let project = Project::test(fs, [], cx).await;
            let multi_workspace =
                cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
            let workspace = multi_workspace
                .read_with(cx, |multi_workspace, _cx| {
                    multi_workspace.workspace().clone()
                })
                .unwrap();
            let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
            cx.simulate_resize(size(px(900.), px(1200.)));

            let connection = StubAgentConnection::new();
            let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
                let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                workspace.focus_panel::<AgentPanel>(window, cx);
                panel
            });
            open_thread_with_connection(&panel, connection.clone(), &mut cx);
            let session_id = active_session_id(&panel, &cx);
            let thread_view = panel.read_with(&cx, |panel, cx| {
                panel
                    .active_thread_view(cx)
                    .expect("thread view should be open")
            });

            Self {
                thread_view,
                connection,
                session_id,
                cx,
            }
        }

        fn send(&mut self, update: acp_v1::SessionUpdate) {
            let connection = self.connection.clone();
            let session_id = self.session_id.clone();
            self.cx.update(|_window, cx| {
                connection.send_update(session_id, update, cx);
            });
            self.cx.run_until_parked();
        }

        fn start(
            &mut self,
            id: &str,
            kind: acp_v1::ToolKind,
            content: Vec<acp_v1::ToolCallContent>,
        ) {
            self.send(acp_v1::SessionUpdate::ToolCall(
                acp_v1::ToolCall::new(acp_v1::ToolCallId::new(id), id)
                    .kind(kind)
                    .status(acp_v1::ToolCallStatus::InProgress)
                    .content(content),
            ));
        }

        fn finish(&mut self, id: &str) {
            self.send(acp_v1::SessionUpdate::ToolCallUpdate(
                acp_v1::ToolCallUpdate::new(
                    acp_v1::ToolCallId::new(id),
                    acp_v1::ToolCallUpdateFields::new().status(acp_v1::ToolCallStatus::Completed),
                ),
            ));
        }

        fn toggle(&mut self, id: &str) {
            let id = acp_v2::ToolCallId::new(id);
            self.thread_view.update(&mut self.cx, |view, cx| {
                view.entry_view_state.update(cx, |state, _cx| {
                    state.toggle_tool_call_expansion(&id);
                });
                cx.notify();
            });
            self.cx.run_until_parked();
        }

        fn is_expanded(&self, id: &str) -> bool {
            let id = acp_v2::ToolCallId::new(id);
            self.thread_view.read_with(&self.cx, |view, cx| {
                view.entry_view_state.read(cx).is_tool_call_expanded(&id)
            })
        }

        fn preview_height(&mut self, selector: &'static str) -> Option<gpui::Pixels> {
            self.cx
                .debug_bounds(selector)
                .map(|bounds| bounds.size.height)
        }
    }

    fn text_content(text: String) -> Vec<acp_v1::ToolCallContent> {
        vec![acp_v1::ToolCallContent::Content(acp_v1::Content::new(
            acp_v1::ContentBlock::Text(acp_v1::TextContent::new(text)),
        ))]
    }

    fn diff_content() -> Vec<acp_v1::ToolCallContent> {
        vec![acp_v1::ToolCallContent::Diff(
            acp_v1::Diff::new("/project/file.txt", "new text").old_text("old text"),
        )]
    }

    #[gpui::test]
    async fn test_auto_collapses_tool_calls_when_they_finish(cx: &mut TestAppContext) {
        let mut test = TestThread::new(
            ToolCallDisplaySettingsContent {
                edit: Some(ToolCallDisplay::Auto),
                other: Some(ToolCallDisplay::Auto),
                ..Default::default()
            },
            cx,
        )
        .await;

        test.start(
            "read",
            acp_v1::ToolKind::Read,
            text_content("output".into()),
        );
        assert!(test.is_expanded("read"));
        test.finish("read");
        assert!(!test.is_expanded("read"));

        test.start("edit", acp_v1::ToolKind::Edit, diff_content());
        assert!(test.is_expanded("edit"));
        test.finish("edit");
        assert!(!test.is_expanded("edit"));

        // A card the user reopened while it ran stays open once it finishes.
        test.start(
            "search",
            acp_v1::ToolKind::Search,
            text_content("output".into()),
        );
        test.toggle("search");
        assert!(!test.is_expanded("search"));
        test.toggle("search");
        assert!(test.is_expanded("search"));
        test.finish("search");
        assert!(test.is_expanded("search"));

        // A card the user collapsed while it ran stays collapsed.
        test.start(
            "fetch",
            acp_v1::ToolKind::Fetch,
            text_content("output".into()),
        );
        test.toggle("fetch");
        test.finish("fetch");
        assert!(!test.is_expanded("fetch"));
    }

    #[gpui::test]
    async fn test_always_modes_override_expand_card_settings(cx: &mut TestAppContext) {
        let mut test = TestThread::new(
            ToolCallDisplaySettingsContent {
                edit: Some(ToolCallDisplay::AlwaysCollapsed),
                other: Some(ToolCallDisplay::AlwaysExpanded),
                ..Default::default()
            },
            cx,
        )
        .await;
        test.cx.update(|_window, cx| {
            assert!(agent_settings::AgentSettings::get_global(cx).expand_edit_card);
        });

        test.start("edit", acp_v1::ToolKind::Edit, diff_content());
        assert!(!test.is_expanded("edit"));
        test.finish("edit");
        assert!(!test.is_expanded("edit"));

        test.start(
            "read",
            acp_v1::ToolKind::Read,
            text_content("output".into()),
        );
        test.finish("read");
        assert!(test.is_expanded("read"));
        test.toggle("read");
        assert!(!test.is_expanded("read"));
    }

    #[gpui::test]
    async fn test_unset_kinds_keep_built_in_behavior(cx: &mut TestAppContext) {
        let mut test = TestThread::new(
            ToolCallDisplaySettingsContent {
                other: Some(ToolCallDisplay::Auto),
                ..Default::default()
            },
            cx,
        )
        .await;

        // `expand_edit_card` defaults to true and nothing collapses the card.
        test.start("edit", acp_v1::ToolKind::Edit, diff_content());
        assert!(test.is_expanded("edit"));
        test.finish("edit");
        assert!(test.is_expanded("edit"));
    }

    #[gpui::test]
    async fn test_preview_constrains_height_until_toggled(cx: &mut TestAppContext) {
        let mut test = TestThread::new(
            ToolCallDisplaySettingsContent {
                other: Some(ToolCallDisplay::Preview),
                ..Default::default()
            },
            cx,
        )
        .await;
        let long_output = (0..100)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n\n");

        test.start("read", acp_v1::ToolKind::Read, text_content(long_output));
        assert!(test.is_expanded("read"));
        let max_height = px(256.);
        let running_height = test
            .preview_height("tool-call-preview-read")
            .expect("preview should render");
        assert!(running_height <= max_height, "{running_height:?}");

        test.finish("read");
        assert!(test.is_expanded("read"));
        let finished_height = test
            .preview_height("tool-call-preview-read")
            .expect("preview should remain");
        assert!(finished_height <= max_height, "{finished_height:?}");

        // The first toggle lifts the constraint, the next one collapses.
        test.toggle("read");
        assert!(test.is_expanded("read"));
        assert_eq!(test.preview_height("tool-call-preview-read"), None);
        let output_height = test
            .cx
            .debug_bounds("tool-call-output-0-0")
            .expect("output should render")
            .size
            .height;
        assert!(output_height > max_height, "{output_height:?}");

        test.toggle("read");
        assert!(!test.is_expanded("read"));
        test.toggle("read");
        assert!(test.is_expanded("read"));
        assert_eq!(test.preview_height("tool-call-preview-read"), None);
    }
}
