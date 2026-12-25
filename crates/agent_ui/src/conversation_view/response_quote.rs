//! Quotes selected parts of an agent's responses in the prompt being written.

use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp_v2;
use collections::HashMap;
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use futures::FutureExt as _;
use gpui::{
    App, ClipboardEntry, ClipboardItem, Context, Entity, Focusable as _, SharedString, Task,
    WeakEntity, Window,
};
use itertools::Itertools as _;
use multi_buffer::{MultiBufferRow, ToOffset as _};
use serde::{Deserialize, Serialize};
use text::{LineEnding, Point};
use util::truncate_and_trailoff;
use workspace::Workspace;
use zed_actions::agent::AddSelectionToThread;

use super::{ThreadView, thread_search_bar::collect_markdowns};
use crate::mention_set::{Mention, MentionSet, insert_crease_for_mention};

const MAX_LABEL_CHARS: usize = 30;
const MAX_TOOLTIP_CHARS: usize = 500;
const MAX_TOOLTIP_LINES: usize = 20;

impl ThreadView {
    pub(super) fn quote_focused_response(
        &mut self,
        _: &AddSelectionToThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A subagent's thread has no message editor to quote in.
        let quote = if self.parent_session_id.is_none() {
            self.focused_response_selection(window, cx)
        } else {
            None
        };
        match quote {
            Some(quote) => self.insert_response_quote(&quote, window, cx),
            None => cx.propagate(),
        }
    }

    fn focused_response_selection(&self, window: &Window, cx: &App) -> Option<String> {
        let entry_view_state = self.entry_view_state.read(cx);
        self.thread
            .read(cx)
            .entries()
            .iter()
            .enumerate()
            .flat_map(|(entry_ix, entry)| collect_markdowns(entry_ix, entry, entry_view_state, cx))
            .find(|markdown| markdown.focus_handle(cx).is_focused(window))?
            .read(cx)
            .selected_markdown()
            .filter(|quote| !quote.trim().is_empty())
    }

    pub(super) fn can_insert_response_quote(&self, quote: &str, cx: &App) -> bool {
        self.parent_session_id.is_none()
            && !quote.trim().is_empty()
            && !self
                .active_editor(cx)
                .read(cx)
                .editor()
                .read(cx)
                .read_only(cx)
    }

    /// Adds `quote` at the cursor of the message being written or edited, and
    /// focuses that message.
    pub(super) fn insert_response_quote(
        &mut self,
        quote: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_insert_response_quote(quote, cx) {
            return;
        }
        let quote = quote.trim_matches(['\r', '\n']);
        let message_editor = self.active_editor(cx);
        let mention_set = message_editor.read(cx).mention_set().clone();
        let editor = message_editor.read(cx).editor().clone();

        let mention_uri = MentionUri::ResponseSelection {
            id: format!("{:08x}", uuid::Uuid::new_v4().as_fields().0),
            line_count: quote.lines().count() as u32,
        };
        // An agent without support for embedded context would only receive the
        // mention's name and URI.
        let supports_mention = self.session_capabilities.read().supports_embedded_context();
        let mention_text = mention_uri.as_link().to_string();

        let start = editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let cursor = editor.selections.newest_anchor().head();
            let offset = cursor.to_offset(&snapshot);
            let start = snapshot
                .anchor_to_buffer_anchor(snapshot.anchor_before(offset))?
                .0;

            let text = if supports_mention {
                format!("{mention_text} ")
            } else {
                let is_at_line_start = snapshot
                    .reversed_chars_at(offset)
                    .next()
                    .is_none_or(|character| character == '\n');
                let separator = if is_at_line_start { "" } else { "\n" };
                format!("{separator}{}\n\n", to_block_quote(quote))
            };
            let end = offset + text.len();
            editor.transact(window, cx, |editor, window, cx| {
                editor.edit([(offset..offset, text)], cx);
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::fit()),
                    window,
                    cx,
                    |selections| selections.select_ranges([end..end]),
                );
            });
            Some(start)
        });

        if supports_mention && let Some(start) = start {
            insert_quote_mention(
                start,
                mention_text.len(),
                mention_uri,
                quote.to_string(),
                &editor,
                &mention_set,
                &self.workspace,
                window,
                cx,
            );
        }

        message_editor.focus_handle(cx).focus(window, cx);
    }
}

fn insert_quote_mention(
    start: text::Anchor,
    link_len: usize,
    mention_uri: MentionUri,
    quote: String,
    editor: &Entity<Editor>,
    mention_set: &Entity<MentionSet>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let mention = Mention::Text {
        content: quote,
        tracked_buffers: Vec::new(),
    };
    let (label, tooltip) = label_and_tooltip(&mention_uri, &mention);
    let Some((crease_id, loading_finished, crease_entity)) = insert_crease_for_mention(
        start,
        link_len,
        label,
        mention_uri.icon_path(cx),
        tooltip,
        Some(mention_uri.clone()),
        Some(workspace.clone()),
        None,
        editor.clone(),
        window,
        cx,
    ) else {
        return;
    };
    drop(loading_finished);
    mention_set.update(cx, |mention_set, cx| {
        mention_set.insert_mention(
            crease_id,
            mention_uri,
            Task::ready(Ok(mention)).shared(),
            crease_entity,
            cx,
        );
    });
}

/// Clipboard metadata with the text of copied quotes, keyed by the URI of the
/// link that stands for the quote in the copied text.
#[derive(Serialize, Deserialize)]
struct ClipboardQuotes {
    response_quotes: HashMap<String, String>,
}

/// Returns a clipboard item for `text` copied from a message, along with the
/// quotes it links to.
pub(crate) fn clipboard_item(
    text: String,
    mention_set: &Entity<MentionSet>,
    cx: &App,
) -> ClipboardItem {
    let response_quotes = quotes_in_text(&text, mention_set, cx);
    if response_quotes.is_empty() {
        ClipboardItem::new_string(text)
    } else {
        ClipboardItem::new_string_with_json_metadata(text, ClipboardQuotes { response_quotes })
    }
}

/// Returns the quotes that `text` links to, keyed by URI.
fn quotes_in_text(
    text: &str,
    mention_set: &Entity<MentionSet>,
    cx: &App,
) -> HashMap<String, String> {
    let mention_set = mention_set.read(cx);
    mention_set
        .creases()
        .iter()
        .filter_map(|crease_id| {
            // Resolving a mention clones its content, which can be large.
            let mention_uri = mention_set.mention_uri_for_crease(crease_id)?;
            if !matches!(mention_uri, MentionUri::ResponseSelection { .. }) {
                return None;
            }
            let uri = mention_uri.to_uri().to_string();
            if !text.contains(&uri) {
                return None;
            }
            match mention_set.resolved_mention_for_crease(crease_id)? {
                (_, Some(Mention::Text { content, .. })) => Some((uri, content)),
                _ => None,
            }
        })
        .collect()
}

/// Copies like `Editor::copy`, which takes the entire line of a cursor without
/// a selection, but leaves out the text of the quotes on it. Returns `None` if
/// there are no quotes to add.
pub(crate) fn copy_lines_with_quotes(
    editor: &Entity<Editor>,
    mention_set: &Entity<MentionSet>,
    cx: &mut App,
) -> Option<String> {
    let display_snapshot = editor.update(cx, |editor, cx| editor.display_snapshot(cx));
    let editor = editor.read(cx);
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let line_mode = editor.selections.line_mode();

    let mut text = String::new();
    let mut needs_separator = false;
    for selection in editor.selections.all::<Point>(&display_snapshot) {
        if needs_separator {
            text.push('\n');
        }
        let is_entire_line = selection.is_empty() || line_mode;
        if is_entire_line {
            let end = Point::new(
                selection.end.row,
                snapshot.line_len(MultiBufferRow(selection.end.row)),
            );
            text.extend(snapshot.text_for_range(Point::new(selection.start.row, 0)..end));
            text.push('\n');
        } else {
            text.extend(snapshot.text_for_range(selection.range()));
        }
        needs_separator = !is_entire_line;
    }
    (!quotes_in_text(&text, mention_set, cx).is_empty()).then_some(text)
}

/// Restores the quotes among the `mentions` of a pasted text, and returns the
/// other mentions. A quote the clipboard has no text for stays a plain link: a
/// mention that can't be resolved would keep the message from being sent.
pub(crate) fn insert_pasted_quotes(
    clipboard: &ClipboardItem,
    mentions: Vec<(multi_buffer::Anchor, usize, MentionUri)>,
    editor: &Entity<Editor>,
    mention_set: &Entity<MentionSet>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Vec<(multi_buffer::Anchor, usize, MentionUri)> {
    let (quotes, other_mentions): (Vec<_>, Vec<_>) = mentions
        .into_iter()
        .partition(|(_, _, uri)| matches!(uri, MentionUri::ResponseSelection { .. }));
    if quotes.is_empty() {
        return other_mentions;
    }

    let clipboard_quotes = clipboard
        .entries()
        .iter()
        .find_map(|entry| match entry {
            ClipboardEntry::String(text) => text.metadata_json::<ClipboardQuotes>(),
            _ => None,
        })
        .map(|quotes| quotes.response_quotes)
        .unwrap_or_default();
    let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
    for (start, link_len, mention_uri) in quotes {
        if let Some(quote) = clipboard_quotes.get(mention_uri.to_uri().as_str())
            && let Some((start, _)) = snapshot.anchor_to_buffer_anchor(start)
        {
            insert_quote_mention(
                start,
                link_len,
                mention_uri,
                quote.clone(),
                editor,
                mention_set,
                workspace,
                window,
                cx,
            );
        }
    }
    other_mentions
}

/// Returns the content to send for a quote to an agent without support for
/// embedded context.
pub(crate) fn block_quote_content(quote: &str) -> acp_v2::ContentBlock {
    format!("\n{}\n\n", to_block_quote(quote)).into()
}

/// Returns how to label a mention in a message. A quote is labeled with an
/// excerpt, so that several of them in one message can be told apart.
pub(crate) fn label_and_tooltip(
    mention_uri: &MentionUri,
    mention: &Mention,
) -> (SharedString, Option<SharedString>) {
    match (mention_uri, mention) {
        (MentionUri::ResponseSelection { .. }, Mention::Text { content, .. }) => {
            let excerpt = content.split_whitespace().join(" ");
            let label = format!("“{}”", truncate_and_trailoff(&excerpt, MAX_LABEL_CHARS));
            (label.into(), Some(tooltip_text(content).into()))
        }
        _ => (mention_uri.name().into(), mention_uri.tooltip_text()),
    }
}

fn tooltip_text(quote: &str) -> String {
    let mut lines = quote.lines();
    let mut text = lines.by_ref().take(MAX_TOOLTIP_LINES).join("\n");
    if lines.next().is_some() {
        text.push_str("\n…");
    }
    truncate_and_trailoff(&text, MAX_TOOLTIP_CHARS)
}

fn to_block_quote(text: &str) -> String {
    // The editor turns a lone `\r` into a line break too, which would end the quote.
    let mut text = text.to_string();
    LineEnding::normalize(&mut text);
    text.lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_string()
            } else {
                format!("> {line}")
            }
        })
        .join("\n")
}

#[cfg(test)]
mod tests {
    use acp_thread::StubAgentConnection;
    use agent_client_protocol::v1::schema as acp_v1;
    use editor::actions::{Copy, Cut, Delete, Paste, Redo, SelectAll, Undo};
    use gpui::{
        KeyBindingContextPredicate, Modifiers, MouseButton, MouseDownEvent, Pixels, TestAppContext,
        VisualTestContext, point, px,
    };

    use super::*;
    use crate::conversation_view::{
        ConversationView,
        tests::{
            StubAgentServer, active_thread, add_to_workspace_with_size, init_test, message_editor,
            setup_conversation_view,
        },
    };

    async fn setup_response<'a>(
        response: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<ConversationView>, &'a mut VisualTestContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(response.into()),
        )]);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        (conversation_view, cx)
    }

    fn first_line(cx: &mut VisualTestContext) -> gpui::Point<Pixels> {
        let bounds = cx.debug_bounds("message-content-1-0-0").expect("response");
        bounds.origin + point(px(12.), px(8.))
    }

    fn last_line(cx: &mut VisualTestContext) -> gpui::Point<Pixels> {
        let bounds = cx.debug_bounds("message-content-1-0-0").expect("response");
        bounds.bottom_left() + point(px(12.), px(-8.))
    }

    fn select_line(position: gpui::Point<Pixels>, cx: &mut VisualTestContext) {
        click(position, 3, cx);
    }

    fn click(position: gpui::Point<Pixels>, click_count: usize, cx: &mut VisualTestContext) {
        cx.simulate_event(MouseDownEvent {
            position,
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    }

    fn message_blocks(
        conversation_view: &Entity<ConversationView>,
        cx: &mut VisualTestContext,
    ) -> Vec<acp_v2::ContentBlock> {
        message_editor(conversation_view, cx)
            .read_with(cx, |editor, cx| editor.draft_content_blocks_snapshot(cx))
    }

    fn displayed_labels(
        conversation_view: &Entity<ConversationView>,
        cx: &mut VisualTestContext,
    ) -> Vec<SharedString> {
        message_editor(conversation_view, cx).read_with(cx, |editor, cx| {
            let mut labels = editor.mention_set().read(cx).displayed_labels(cx);
            labels.sort();
            labels
        })
    }

    #[track_caller]
    fn assert_quote(block: &acp_v2::ContentBlock, expected_text: &str) -> String {
        let acp_v2::ContentBlock::Resource(resource) = block else {
            panic!("expected a quote, got {block:?}");
        };
        let acp_v2::EmbeddedResourceResource::TextResourceContents(contents) = &resource.resource
        else {
            panic!("expected text contents, got {resource:?}");
        };
        assert_eq!(contents.text, expected_text);
        contents.uri.clone()
    }

    #[track_caller]
    fn assert_text(block: &acp_v2::ContentBlock, expected_text: &str) {
        let acp_v2::ContentBlock::Text(text) = block else {
            panic!("expected text, got {block:?}");
        };
        assert_eq!(text.text, expected_text);
    }

    #[gpui::test]
    async fn test_quote_selections_and_reply_to_each(cx: &mut TestAppContext) {
        let (conversation_view, cx) =
            setup_response("Use a **new** module.\n\nKeep the old setting.", cx).await;

        let position = first_line(cx);
        select_line(position, cx);
        cx.dispatch_action(AddSelectionToThread);
        cx.run_until_parked();
        cx.simulate_input("Agreed. ");

        let position = last_line(cx);
        select_line(position, cx);
        cx.dispatch_action(AddSelectionToThread);
        cx.run_until_parked();
        cx.simulate_input("Why?");

        let blocks = message_blocks(&conversation_view, cx);
        let [first_quote, first_reply, second_quote, second_reply] = blocks.as_slice() else {
            panic!("expected two quotes with replies, got {blocks:?}");
        };
        let first_uri = assert_quote(first_quote, "Use a **new** module.");
        assert_text(first_reply, " Agreed. ");
        let second_uri = assert_quote(second_quote, "Keep the old setting.");
        assert_text(second_reply, " Why?");
        assert_ne!(
            first_uri, second_uri,
            "quotes with as many lines must have distinct URIs"
        );

        let labels = displayed_labels(&conversation_view, cx);
        assert_eq!(
            labels,
            ["“Keep the old setting.”", "“Use a **new** module.”"]
        );

        // Drafts and sent messages are rebuilt from their content blocks.
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_message(blocks.clone(), window, cx);
        });
        cx.run_until_parked();
        assert_eq!(message_blocks(&conversation_view, cx), blocks);
        assert_eq!(displayed_labels(&conversation_view, cx), labels);
    }

    #[gpui::test]
    async fn test_quote_from_context_menu(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_response("Use a new module.", cx).await;

        let position = first_line(cx);
        select_line(position, cx);
        cx.simulate_mouse_down(position, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        let menu_item = cx
            .debug_bounds("MENU_ITEM-Add to Agent Thread")
            .expect("menu item");
        cx.simulate_click(menu_item.center(), Modifiers::default());
        cx.run_until_parked();
        cx.simulate_input("Why?");

        let blocks = message_blocks(&conversation_view, cx);
        let [quote, reply] = blocks.as_slice() else {
            panic!("expected a quote with a reply, got {blocks:?}");
        };
        assert_quote(quote, "Use a new module.");
        assert_text(reply, " Why?");
    }

    #[gpui::test]
    async fn test_quote_as_text_without_embedded_context(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_response("Use a new module.", cx).await;
        active_thread(&conversation_view, cx).update(cx, |view, _| {
            view.session_capabilities
                .write()
                .set_prompt_capabilities(acp_v2::PromptCapabilities::new());
        });
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.insert_text("About this:", window, cx);
        });

        let position = first_line(cx);
        select_line(position, cx);
        cx.dispatch_action(AddSelectionToThread);
        cx.run_until_parked();
        cx.simulate_input("Why?");

        assert_eq!(
            message_editor(&conversation_view, cx).read_with(cx, |editor, cx| editor.text(cx)),
            "About this:\n> Use a new module.\n\nWhy?"
        );
    }

    #[gpui::test]
    async fn test_nothing_is_quoted_without_a_selection(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_response("Use a new module.", cx).await;

        let position = first_line(cx);
        cx.simulate_click(position, Modifiers::default());
        cx.dispatch_action(AddSelectionToThread);
        cx.run_until_parked();

        assert_eq!(message_blocks(&conversation_view, cx), []);
        let message_editor = message_editor(&conversation_view, cx);
        assert!(
            !cx.update(|window, cx| message_editor.focus_handle(cx).is_focused(window)),
            "the response keeps the focus"
        );
    }

    #[gpui::test]
    async fn test_key_context_tells_whether_a_response_is_selected(cx: &mut TestAppContext) {
        let (_conversation_view, cx) = setup_response("Use a new module.", cx).await;
        let matches = |predicate: &str, cx: &mut VisualTestContext| {
            let predicate = KeyBindingContextPredicate::parse(predicate).expect("valid predicate");
            cx.update(|window, _| predicate.depth_of(&window.context_stack()).is_some())
        };

        let position = first_line(cx);
        for (click_count, selected) in [(1, false), (3, true), (1, false)] {
            click(position, click_count, cx);
            assert!(matches("AcpThread > Markdown", cx));
            assert_eq!(
                matches("AcpThread > Markdown && selection", cx),
                selected,
                "after {click_count} clicks"
            );
        }
    }

    async fn setup_quote(
        cx: &mut TestAppContext,
    ) -> (Entity<ConversationView>, &mut VisualTestContext) {
        let (conversation_view, cx) = setup_response("Use a new module.", cx).await;
        let position = first_line(cx);
        select_line(position, cx);
        cx.dispatch_action(AddSelectionToThread);
        cx.run_until_parked();
        (conversation_view, cx)
    }

    #[track_caller]
    fn assert_only_quote(
        conversation_view: &Entity<ConversationView>,
        expected_text: &str,
        cx: &mut VisualTestContext,
    ) {
        let blocks = message_blocks(conversation_view, cx);
        let [quote] = blocks.as_slice() else {
            panic!("expected a quote, got {blocks:?}");
        };
        assert_quote(quote, expected_text);
        let displayed_text = message_editor(conversation_view, cx).update(cx, |editor, cx| {
            editor
                .editor()
                .update(cx, |editor, cx| editor.display_text(cx))
        });
        assert!(
            !displayed_text.contains("zed:///"),
            "the link is folded: {displayed_text:?}"
        );
    }

    #[gpui::test]
    async fn test_quote_is_saved_in_draft(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_quote(cx).await;

        let draft = active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            view.thread.read(cx).draft_prompt().map(<[_]>::to_vec)
        });
        assert_eq!(draft, Some(message_blocks(&conversation_view, cx)));
    }

    #[gpui::test]
    async fn test_quote_survives_copy_cut_and_paste(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_quote(cx).await;

        cx.dispatch_action(SelectAll);
        cx.dispatch_action(Cut);
        assert_eq!(message_blocks(&conversation_view, cx), []);
        cx.dispatch_action(Paste);
        cx.run_until_parked();
        assert_only_quote(&conversation_view, "Use a new module.", cx);
        let labels = displayed_labels(&conversation_view, cx);
        assert_eq!(labels, ["“Use a new module.”"]);

        cx.dispatch_action(SelectAll);
        cx.dispatch_action(Copy);
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.clear(window, cx);
        });
        cx.dispatch_action(Paste);
        cx.run_until_parked();
        assert_only_quote(&conversation_view, "Use a new module.", cx);
    }

    #[gpui::test]
    async fn test_copy_current_line(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_quote(cx).await;
        cx.simulate_input("Why?");

        cx.dispatch_action(Copy);
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.clear(window, cx);
        });
        cx.dispatch_action(Paste);
        cx.simulate_input("next line");
        let blocks = message_blocks(&conversation_view, cx);
        let [quote, text] = blocks.as_slice() else {
            panic!("expected a quote with text, got {blocks:?}");
        };
        assert_quote(quote, "Use a new module.");
        assert_text(text, " Why?\nnext line");

        // A line without quotes is left to the editor, which marks it as an
        // entire line.
        cx.dispatch_action(Copy);
        let clipboard = cx.read_from_clipboard().expect("copied line");
        assert_eq!(clipboard.text().as_deref(), Some("next line\n"));
        let is_entire_line = clipboard.entries().iter().any(|entry| {
            matches!(entry, ClipboardEntry::String(text)
                if text
                    .metadata_json::<Vec<editor::ClipboardSelection>>()
                    .is_some_and(|selections| selections.iter().all(|selection| selection.is_entire_line)))
        });
        assert!(is_entire_line);
    }

    #[gpui::test]
    async fn test_copy_lines_of_several_cursors(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_quote(cx).await;
        let link = message_editor(&conversation_view, cx)
            .read_with(cx, |editor, cx| editor.text(cx).trim().to_string());

        let copy_with_cursors = |cursors: [Point; 2], cx: &mut VisualTestContext| {
            message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
                editor.editor().update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges(cursors.map(|cursor| cursor..cursor));
                    });
                });
            });
            cx.dispatch_action(Copy);
            cx.read_from_clipboard()
                .and_then(|clipboard| clipboard.text())
                .expect("copied lines")
        };

        let line_end = Point::new(0, link.len() as u32 + 1);
        assert_eq!(
            copy_with_cursors([Point::zero(), line_end], cx),
            format!("{link} \n{link} \n")
        );
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_cursor_offset(link.len() + 1, window, cx);
            editor.insert_text("\n", window, cx);
        });
        assert_eq!(
            copy_with_cursors([Point::zero(), Point::new(1, 0)], cx),
            format!("{link} \n\n")
        );
    }

    #[gpui::test]
    async fn test_pasted_link_without_quote_can_be_sent(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_response("Use a new module.", cx).await;
        let link = "[@Response (1 line)](zed:///agent/response-selection?id=1&lines=1)";
        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.paste_item(&ClipboardItem::new_string(link.into()), window, cx);
        });
        cx.run_until_parked();

        let (blocks, _) = message_editor
            .update(cx, |editor, cx| editor.contents(false, cx))
            .await
            .expect("the message can be sent");
        let [text] = blocks.as_slice() else {
            panic!("expected the pasted text, got {blocks:?}");
        };
        assert_text(text, link);
    }

    #[gpui::test]
    async fn test_quote_survives_undo_and_redo(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_quote(cx).await;

        cx.dispatch_action(Undo);
        cx.run_until_parked();
        assert_eq!(message_blocks(&conversation_view, cx), []);
        cx.dispatch_action(Redo);
        cx.run_until_parked();
        assert_only_quote(&conversation_view, "Use a new module.", cx);

        cx.dispatch_action(SelectAll);
        cx.dispatch_action(Delete);
        cx.run_until_parked();
        assert_eq!(message_blocks(&conversation_view, cx), []);
        cx.dispatch_action(Undo);
        cx.run_until_parked();
        assert_only_quote(&conversation_view, "Use a new module.", cx);
    }

    #[gpui::test]
    async fn test_quote_is_sent_as_text_once_embedded_context_is_unsupported(
        cx: &mut TestAppContext,
    ) {
        let (conversation_view, cx) = setup_quote(cx).await;
        cx.simulate_input("Why?");
        active_thread(&conversation_view, cx).update(cx, |view, _| {
            view.session_capabilities
                .write()
                .set_prompt_capabilities(acp_v2::PromptCapabilities::new());
        });

        let blocks = message_blocks(&conversation_view, cx);
        let [quote, reply] = blocks.as_slice() else {
            panic!("expected a quote with a reply, got {blocks:?}");
        };
        assert_text(quote, "\n> Use a new module.\n\n");
        assert_text(reply, " Why?");
    }

    #[gpui::test]
    async fn test_context_menu_hides_quoting_in_read_only_message(cx: &mut TestAppContext) {
        let (conversation_view, cx) = setup_response("Use a new module.", cx).await;
        message_editor(&conversation_view, cx)
            .update(cx, |editor, cx| editor.set_read_only(true, cx));

        let position = first_line(cx);
        select_line(position, cx);
        cx.simulate_mouse_down(position, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();

        assert!(cx.debug_bounds("MENU_ITEM-Copy as Markdown").is_some());
        assert!(cx.debug_bounds("MENU_ITEM-Add to Agent Thread").is_none());
    }

    #[test]
    fn test_label_and_tooltip() {
        let label_and_tooltip = |content: &str| {
            let (label, tooltip) = label_and_tooltip(
                &MentionUri::ResponseSelection {
                    id: "1".into(),
                    line_count: content.lines().count() as u32,
                },
                &Mention::Text {
                    content: content.into(),
                    tracked_buffers: Vec::new(),
                },
            );
            (label.to_string(), tooltip.expect("tooltip").to_string())
        };

        assert_eq!(
            label_and_tooltip("- one\n- two"),
            ("“- one - two”".into(), "- one\n- two".into())
        );
        let (label, _) = label_and_tooltip(&"選択".repeat(20));
        assert_eq!(label, format!("“{}…”", "選択".repeat(15)));
        let (_, tooltip) = label_and_tooltip(&"line\n".repeat(MAX_TOOLTIP_LINES + 1));
        assert_eq!(tooltip, format!("{}…", "line\n".repeat(MAX_TOOLTIP_LINES)));
    }

    #[test]
    fn test_to_block_quote() {
        assert_eq!(
            to_block_quote("text\n\n```rust\ncode\n```"),
            "> text\n>\n> ```rust\n> code\n> ```"
        );
        assert_eq!(
            to_block_quote("one\r\rtwo\r\nthree"),
            "> one\n>\n> two\n> three"
        );
    }
}
