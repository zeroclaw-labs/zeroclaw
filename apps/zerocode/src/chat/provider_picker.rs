//! The provider picker has two scopes. Rows and Enter stay session-only.
//! Saving a default requires a second view naming both the agent and profile.

use crate::{
    display_width::display_width,
    i18n::{t, t_args},
    keymap::{Chord, ConfigEditorAction, ModalAction, RebindableActions, action_key_labels},
    mouse, theme,
    widgets::{PickerState, render_scroll_track, truncate_to_width},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Clear, Paragraph, Wrap},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hit {
    Row(usize),
    Save,
    Cancel,
}

struct Action {
    text: Paragraph<'static>,
    rect: Rect,
    hit: Hit,
}

pub(super) struct Layout {
    pub(super) panel: Rect,
    pub(super) can_save: bool,
    title: String,
    body: Rect,
    first: usize,
    question: Option<Paragraph<'static>>,
    actions: Vec<Action>,
}

impl Layout {
    pub(super) fn hit(&self, col: u16, row: u16) -> Option<Hit> {
        for action in &self.actions {
            if mouse::in_rect(col, row, action.rect) {
                return Some(action.hit);
            }
        }
        if self.question.is_none() && mouse::in_rect(col, row, self.body) {
            return Some(Hit::Row(self.first + usize::from(row - self.body.y)));
        }
        None
    }
}

/// The keys that save. A key the picker already uses never does, whatever the
/// key bindings say: one of them opened this view and others cancel it.
pub(super) fn save_chords() -> Vec<Chord> {
    let used = ModalAction::resolved_bindings();
    ConfigEditorAction::Save
        .resolved()
        .into_iter()
        .filter(|chord| !used.iter().any(|(other, _)| other.same_key(chord)))
        .collect()
}

fn action(id: &str, keys: Vec<String>, style: Style, hit: Hit) -> Action {
    let mut key = keys.into_iter().next().unwrap_or_default();
    if key == " " {
        key = t("zc-chat-provider-space");
    }
    let label = t_args(id, &[("key", &key)]);
    let text = Paragraph::new(label)
        .style(style)
        .centered()
        .wrap(Wrap { trim: true });
    Action {
        text,
        hit,
        rect: Rect::default(),
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

pub(super) fn layout(
    area: Rect,
    picker: &PickerState,
    agent: &str,
    confirm: bool,
) -> Option<Layout> {
    let profile = picker.selected()?;
    if area.is_empty() {
        return None;
    }
    let title = t(if confirm {
        "zc-chat-provider-confirm"
    } else {
        "zc-chat-provider-title"
    });
    let width = area.width.min(66);
    let inner = width.saturating_sub(4);
    // The same columns in both views, with Save on opposite sides: a
    // double-click on the original action must never confirm persistence.
    let left = inner.saturating_sub(2) * 2 / 5;
    let right = inner.saturating_sub(left + 2);
    let cancel = || {
        action(
            "zc-chat-provider-cancel",
            action_key_labels(ModalAction::Confirm),
            theme::selected_style(),
            Hit::Cancel,
        )
    };
    let mut actions = if confirm {
        vec![
            action(
                "zc-chat-provider-save",
                save_chords().iter().map(Chord::display).collect(),
                theme::warn_style(),
                Hit::Save,
            ),
            cancel(),
        ]
    } else {
        vec![
            action(
                "zc-chat-provider-session",
                action_key_labels(ModalAction::Confirm),
                theme::heading_style(),
                Hit::Row(picker.cursor),
            ),
            action(
                "zc-chat-provider-default",
                action_key_labels(ModalAction::Toggle),
                theme::accent_style(),
                Hit::Save,
            ),
        ]
    };
    let question = confirm.then(|| {
        Paragraph::new(vec![
            Line::styled(
                t_args("zc-chat-provider-agent", &[("agent", agent)]),
                theme::body_style(),
            ),
            Line::styled(
                t_args("zc-chat-provider-profile", &[("profile", profile)]),
                theme::heading_style(),
            ),
            Line::styled(t("zc-chat-provider-warning"), theme::dim_style()),
        ])
        .wrap(Wrap { trim: false })
    });
    let footer = actions[0]
        .text
        .line_count(left.max(1))
        .max(actions[1].text.line_count(right.max(1)));
    let available = usize::from(area.height).saturating_sub(footer + 3);
    let rows = question.as_ref().map_or_else(
        || picker.items.len().min(available),
        |message| message.line_count(inner.max(1)),
    );
    if rows == 0
        || rows > available
        || left < 4
        || display_width(&title) > usize::from(inner)
        || agent.is_empty()
        || profile.is_empty()
        || agent.chars().chain(profile.chars()).any(char::is_control)
    {
        let panel = centered(area, width, area.height.min(4));
        let mut button = cancel();
        button.rect = panel.inner(ratatui::layout::Margin::new(1, 1));
        return Some(Layout {
            panel,
            title: t("zc-chat-provider-resize"),
            can_save: false,
            body: Rect::default(),
            first: 0,
            question: None,
            actions: vec![button],
        });
    }

    let panel = centered(area, width, (rows + footer + 3) as u16);
    let body = Rect::new(panel.x + 2, panel.y + 1, inner, rows as u16);
    let y = body.bottom() + 1;
    actions[0].rect = Rect::new(body.x, y, left, footer as u16);
    actions[1].rect = Rect::new(body.x + left + 2, y, right, footer as u16);
    Some(Layout {
        panel,
        title,
        body,
        actions,
        question,
        can_save: true,
        first: (picker.cursor + 1).saturating_sub(rows),
    })
}

/// Draw the picker. Returns its panel, or `None` when the target does not fit.
pub(super) fn draw(
    frame: &mut Frame,
    area: Rect,
    picker: &PickerState,
    agent: &str,
    confirm: bool,
) -> Option<Rect> {
    let view = layout(area, picker, agent, confirm)?;
    frame.render_widget(Clear, view.panel);
    frame.render_widget(theme::outlined_popup_block(&view.title), view.panel);
    if let Some(message) = view.question {
        frame.render_widget(message, view.body);
    } else if !view.body.is_empty() {
        for row in 0..view.body.height {
            let index = view.first + usize::from(row);
            let text = truncate_to_width(&picker.items[index], usize::from(view.body.width));
            let style = if index == picker.cursor {
                theme::selected_style()
            } else {
                theme::body_style()
            };
            frame.render_widget(
                Paragraph::new(text).style(style),
                Rect::new(view.body.x, view.body.y + row, view.body.width, 1),
            );
        }
        render_scroll_track(frame, view.body, picker.items.len(), view.first);
    }
    for button in view.actions {
        frame.render_widget(button.text, button.rect);
    }
    view.can_save.then_some(view.panel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn screen(size: Rect, picker: &PickerState, agent: &str, confirm: bool) -> String {
        let mut term = Terminal::new(TestBackend::new(size.width, size.height)).unwrap();
        term.draw(|f| {
            draw(f, size, picker, agent, confirm);
        })
        .unwrap();
        let buffer = term.backend().buffer();
        (0..size.height)
            .map(|y| {
                (0..size.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn scrolling_and_clicking_share_the_visible_provider_rows() {
        let picker = PickerState::new(
            (0..20).map(|i| format!("local.p{i:02}")).collect(),
            Some("local.p13"),
        );
        let area = Rect::new(0, 0, 80, 8);
        let list = layout(area, &picker, "research", false).unwrap();
        let rendered = screen(area, &picker, "research", false);
        assert!(list.first > 0);
        for y in list.body.y..list.body.bottom() {
            let Some(Hit::Row(index)) = list.hit(list.body.x, y) else {
                panic!("expected provider row")
            };
            assert!(
                rendered
                    .lines()
                    .nth(y as usize)
                    .unwrap()
                    .contains(&picker.items[index])
            );
            assert_eq!(list.hit(list.body.right(), y), None);
        }
        assert_eq!(
            list.hit(list.body.x, list.body.bottom() - 1),
            Some(Hit::Row(picker.cursor))
        );
        assert!(rendered.contains(&t("zc-chat-provider-space")));
    }

    #[test]
    fn confirmation_names_the_target_and_a_repeat_click_never_saves() {
        let picker = PickerState::new(vec!["local.模型demo".into()], None);
        for width in [40, 80] {
            let area = Rect::new(0, 0, width, 14);
            let list = layout(area, &picker, "research", false).unwrap();
            let confirmation = layout(area, &picker, "research", true).unwrap();
            let rendered = screen(area, &picker, "research", true);
            assert!(confirmation.can_save && rendered.contains("research"));
            assert!(rendered.contains("local.") && rendered.contains("demo"));
            assert!(rendered.contains("模") && rendered.contains("型"));
            let open = list.actions[1].rect;
            assert_eq!(list.hit(open.x, open.y), Some(Hit::Save));
            for x in open.x..open.right() {
                assert_ne!(confirmation.hit(x, open.y), Some(Hit::Save));
            }
            for button in &confirmation.actions {
                assert_eq!(
                    confirmation.hit(button.rect.x, button.rect.y),
                    Some(button.hit)
                );
            }
        }
    }

    /// The button offers a key that works. With none left it still takes a click.
    #[test]
    fn save_button_offers_only_a_key_the_picker_does_not_use() {
        use crate::config::keybindings::build_override_table;
        use crate::keymap::overrides;
        let _guard = overrides::TEST_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let picker = PickerState::new(vec!["local.demo".into()], None);
        let area = Rect::new(0, 0, 80, 14);
        let ctrl_s = Chord::ctrl('s');
        for (action, keys, offered) in [
            (
                "config_editor.save",
                vec![Chord::char(' '), ctrl_s.clone()],
                Some(&ctrl_s),
            ),
            ("modal.toggle", vec![ctrl_s.clone()], None),
        ] {
            overrides::reset();
            let table = build_override_table([(action.to_string(), keys)].into()).unwrap();
            overrides::set_active(table);
            let key = offered.map(Chord::display).unwrap_or_default();
            let label = t_args("zc-chat-provider-save", &[("key", &key)]);
            let rendered = screen(area, &picker, "research", true);
            assert!(rendered.contains(label.trim()), "{action}: {rendered}");
            assert_eq!(rendered.contains(&ctrl_s.display()), offered.is_some());
            let confirmation = layout(area, &picker, "research", true).unwrap();
            let save = confirmation.actions[0].rect;
            assert_eq!(confirmation.hit(save.x, save.y), Some(Hit::Save));
        }
        overrides::reset();
    }

    #[test]
    fn shrinking_confirmation_hides_save_when_target_no_longer_fits() {
        let picker = PickerState::new(vec![format!("local.{}", "界".repeat(48))], None);
        for (width, height) in [(1, 1), (10, 2), (20, 6), (40, 7), (80, 4)] {
            let area = Rect::new(0, 0, width, height);
            let confirm = layout(area, &picker, "research", true).unwrap();
            assert!(!confirm.can_save);
            assert_eq!(confirm.actions.len(), 1);
            assert_eq!(confirm.actions[0].hit, Hit::Cancel);
            let _ = screen(area, &picker, "research", true);
        }
        assert!(layout(Rect::default(), &picker, "research", true).is_none());
    }
}
