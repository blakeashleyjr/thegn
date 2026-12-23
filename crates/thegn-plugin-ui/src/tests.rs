use super::*;
use serde_json::json;
use thegn_core::plugin_app::ChoiceOption;

fn form(scope: &str, instance: &str, value: &str) -> AppView {
    serde_json::from_value(json!({"state_scope":scope,"revision":1,"root":{"kind":"form","id":"edit","instance":instance,"title":"Edit","fields":[{"id":"title","label":"Title","value":value}],"submit":"Save"}})).unwrap()
}
fn ui(view: AppView) -> UiEngine {
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(5, 7, 50, 15));
    ui
}
fn ctrl(key: Key) -> InputEvent {
    InputEvent::Key {
        key,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    }
}
fn value(ui: &UiEngine, scope: &str, instance: &str) -> String {
    ui.recovery_values(scope, "edit", instance).unwrap()["title"].clone()
}
#[test]
fn text_scroll_is_clamped_to_wrapped_content_and_can_return_to_top() {
    let view = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{"kind":"text","id":"text","title":"Text","text":"abcdefghijklmnopqrstuvwxyz123456"}
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 10, 5));
    for _ in 0..100 {
        ui.input(InputEvent::key(Key::Down));
    }
    assert_eq!(ui.scroll.get("text"), Some(&1));
    ui.input(InputEvent::key(Key::Up));
    assert_eq!(ui.scroll.get("text"), Some(&0));
}

#[test]
fn text_wrapped_line_count_is_cached_and_invalidated_by_width_and_view() {
    let long_text = "x".repeat(80);
    let view = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{"kind":"text","id":"text","title":"Text","text":long_text}
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 10, 5));
    assert_eq!(ui.wrapped_line_computations, 1);

    ui.prepare(Rect::new(0, 0, 10, 5));
    ui.input(InputEvent::key(Key::Down));
    assert_eq!(ui.wrapped_line_computations, 1);

    ui.input(InputEvent::key(Key::PageDown));
    assert_eq!(ui.scroll.get("text"), Some(&7));
    ui.prepare(Rect::new(0, 0, 20, 5));
    assert_eq!(ui.wrapped_line_computations, 2);
    assert_eq!(ui.scroll.get("text"), Some(&2));

    let replacement = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":2,
        "root":{"kind":"text","id":"text","title":"Text","text":"short"}
    }))
    .unwrap();
    ui.replace_view(replacement).unwrap();
    ui.prepare(Rect::new(0, 0, 20, 5));
    assert_eq!(ui.wrapped_line_computations, 3);
    assert_eq!(ui.scroll.get("text"), Some(&0));
    assert_eq!(ui.text_line_counts.len(), 1);
}

#[test]
fn text_scroll_uses_renderer_wrapping_and_never_paints_a_blank_tail() {
    let view = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{"kind":"text","id":"text","title":"Text","text":"abcd efgh"}
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 6, 3));
    for _ in 0..20 {
        ui.input(InputEvent::key(Key::Down));
    }
    ui.prepare(Rect::new(0, 0, 6, 3));
    assert_eq!(ui.scroll.get("text"), Some(&1));

    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("efgh"));
}

#[test]
fn text_scroll_uses_rendered_wrapping_for_format_controls() {
    let view = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{"kind":"text","id":"text","title":"Text","text":"a\u{200b}\u{200b}\u{200b}b"}
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 6, 3));
    for _ in 0..20 {
        ui.input(InputEvent::key(Key::Down));
    }
    ui.prepare(Rect::new(0, 0, 6, 3));
    assert_eq!(ui.scroll.get("text"), Some(&1));

    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert_eq!(buffer.cell((1, 1)).unwrap().symbol(), "b");
    assert!(!rendered.chars().any(thegn_core::terminal_text::is_format));
}

#[test]
fn text_scroll_survives_a_collapsed_split_hiding_the_widget() {
    let view = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{
            "kind":"split","id":"root","children":[
                {"kind":"text","id":"text","title":"Text","text":"line 0\nline 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9"},
                {"kind":"list","id":"other","title":"Other","items":[]}
            ]
        }
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 40, 7));
    ui.input(InputEvent::key(Key::PageDown));
    ui.prepare(Rect::new(0, 0, 40, 7));
    assert_eq!(ui.scroll.get("text"), Some(&5));

    ui.input(InputEvent::key(Key::Tab));
    ui.prepare(Rect::new(0, 0, 40, 7));
    assert_eq!(ui.scroll.get("text"), Some(&5));
    ui.input(InputEvent::key(Key::Tab));
    ui.prepare(Rect::new(0, 0, 40, 7));

    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("line 5"));
}

#[test]
fn table_sort_direction_resets_after_changing_columns() {
    let view = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{
            "kind":"table","id":"table","title":"Table",
            "columns":[
                {"id":"first","label":"First","sortable":true},
                {"id":"second","label":"Second","sortable":true}
            ],
            "rows":[{"id":"row","cells":["a","b"]}]
        }
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 30, 8));
    let first_sort = ui.input(InputEvent::key(Key::Char('s')));
    assert!(first_sort.intents.iter().any(|event| matches!(
        event,
        AppEvent::Sort { column, descending: true, .. } if column == "first"
    )));
    ui.input(InputEvent::key(Key::Right));
    let second_sort = ui.input(InputEvent::key(Key::Char('s')));
    assert!(second_sort.intents.iter().any(|event| matches!(
        event,
        AppEvent::Sort { column, descending: true, .. } if column == "second"
    )));
}

#[test]
fn f2_is_not_interpreted_by_the_engine() {
    let mut ui = ui(form("a", "1", "base"));
    ui.input(InputEvent::key(Key::Function(2)));
    assert!(!ui.recovery_open());
}

#[test]
fn ascii_glyph_set_reaches_the_painter() {
    let mut ui = UiEngine::new(Theme::prism());
    ui.set_glyphs(thegn_core::termcaps::glyphs(
        thegn_core::termcaps::UnicodeLevel::Ascii,
    ));
    ui.prepare(Rect::new(0, 0, 40, 2));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Waiting for plugin..."));
    assert!(!rendered.contains('…'));
}

#[test]
fn refresh_prunes_baseline_of_removed_clean_field() {
    let mut initial = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut initial.root {
        fields.push(Field {
            id: "old".into(),
            label: "Old".into(),
            value: "stale".into(),
            ..Field::default()
        });
    }
    let mut ui = ui(initial);
    assert_eq!(ui.retained_bytes(), "stale".len() * 2);
    ui.replace_view(form("a", "1", "")).unwrap();
    assert_eq!(ui.retained_bytes(), 0);
}

#[test]
fn pending_refresh_prunes_baseline_before_submission_acknowledgment() {
    let mut initial = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut initial.root {
        fields.push(Field {
            id: "old".into(),
            label: "Old".into(),
            value: "stale".into(),
            ..Field::default()
        });
    }
    let mut ui = ui(initial);
    assert_eq!(ui.retained_bytes(), "stale".len() * 2);
    let output = ui.input(ctrl(Key::Enter));
    let submission = output
        .intents
        .into_iter()
        .find_map(|e| {
            if let AppEvent::Submit(s) = e {
                Some(s)
            } else {
                None
            }
        })
        .unwrap();
    ui.mark_submitted("edit", "1");
    ui.replace_view(form("a", "1", "")).unwrap();
    assert_eq!(ui.retained_bytes(), 0);
    ui.acknowledge(
        "a",
        "edit",
        "1",
        submission.draft_version,
        &submission.values,
        &AppEventResult::default(),
        true,
    );
    assert_eq!(ui.retained_bytes(), 0);
}

#[test]
fn grid_paste_normalizes_line_endings_before_delivery() {
    let view: AppView = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{"kind":"grid","id":"grid","width":20,"height":5,"cells":[],"cursor":null}
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 20, 5));
    let out = ui.input(InputEvent::Paste("one\r\ntwo\rthree".into()));
    let text = out
        .intents
        .into_iter()
        .find_map(|event| match event {
            AppEvent::Paste { text, .. } => Some(text),
            _ => None,
        })
        .unwrap();
    assert_eq!(text, "one\ntwo\nthree");
    let params = thegn_core::plugin_app::AppEventParams {
        surface: "s".into(),
        session: "t".into(),
        state_scope: "a".into(),
        revision: 1,
        focus_ticket: None,
        event: AppEvent::Paste {
            widget: "grid".into(),
            text,
        },
    };
    assert!(params.validate().is_ok());
}

#[test]
fn dirty_refresh_preserves_typing_and_clean_fields_refresh() {
    let mut ui = ui(form("a", "1", "base"));
    ui.input(InputEvent::key(Key::Char('!')));
    ui.replace_view(form("a", "1", "remote")).unwrap();
    assert_eq!(value(&ui, "a", "1"), "base!");
    let mut clean = ui::UiEngine::new(Theme::prism());
    clean.replace_view(form("a", "1", "old")).unwrap();
    clean.replace_view(form("a", "1", "new")).unwrap();
    assert_eq!(value(&clean, "a", "1"), "new");
}
mod ui {
    pub use crate::UiEngine;
}
#[test]
fn account_scope_and_form_instance_isolate_drafts_and_keep_recovery() {
    let mut ui = ui(form("alice", "one", "Alice"));
    ui.input(InputEvent::key(Key::Char('!')));
    ui.replace_view(form("bob", "one", "Bob")).unwrap();
    assert_eq!(value(&ui, "bob", "one"), "Bob");
    assert_eq!(ui.recovery_count(), 1);
    ui.input(InputEvent::key(Key::Char('?')));
    ui.replace_view(form("alice", "two", "Different")).unwrap();
    assert_eq!(value(&ui, "alice", "two"), "Different");
    assert_eq!(ui.recovery_count(), 2);
    assert_eq!(value(&ui, "alice", "one"), "Alice!");
}
#[test]
fn acknowledgment_of_old_draft_never_erases_new_typing() {
    let mut ui = ui(form("a", "1", ""));
    ui.input(InputEvent::key(Key::Char('A')));
    let output = ui.input(ctrl(Key::Enter));
    let submission = output
        .intents
        .into_iter()
        .find_map(|e| {
            if let AppEvent::Submit(s) = e {
                Some(s)
            } else {
                None
            }
        })
        .unwrap();
    ui.mark_submitted("edit", "1");
    ui.input(InputEvent::key(Key::Char('B')));
    ui.acknowledge(
        "a",
        "edit",
        "1",
        submission.draft_version,
        &submission.values,
        &AppEventResult::default(),
        true,
    );
    assert_eq!(value(&ui, "a", "1"), "AB");
    assert_eq!(ui.dirty_records(), 1);
}
#[test]
fn malformed_replacement_keeps_last_good_view() {
    let mut ui = ui(form("a", "1", "kept"));
    let mut broken = form("a", "2", "other");
    if let Widget::Form { fields, .. } = &mut broken.root {
        fields.push(fields[0].clone());
    }
    assert!(ui.replace_view(broken).is_err());
    assert_eq!(ui.view().unwrap().root.id(), "edit");
    assert_eq!(value(&ui, "a", "1"), "kept");
}
#[test]
fn current_caret_respects_nonzero_origin_and_horizontal_scroll() {
    let mut ui = ui(form("a", "1", "abcdef"));
    assert_eq!(ui.cursor(), Some((21, 8)));
    ui.prepare(Rect::new(5, 7, 12, 6));
    let (x, y) = ui.cursor().unwrap();
    assert!((5..17).contains(&x) && (7..13).contains(&y));
    let mut buffer = Buffer::empty(Rect::new(5, 7, 12, 6));
    ui.paint(&mut buffer);
    assert_eq!(ui.cursor(), Some((x, y)));
}

#[test]
fn initial_zero_viewport_and_later_expansion_preserve_visible_draft_context() {
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(form("stable", "same", "baseline")).unwrap();
    ui.prepare(Rect::default());
    ui.prepare(Rect::new(0, 0, 80, 24));
    ui.input(InputEvent::Paste("kept".into()));
    let rendered = |ui: &UiEngine| {
        let mut buffer = Buffer::empty(ui.area);
        ui.paint(&mut buffer);
        buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    assert!(rendered(&ui).contains("baselinekept"));
    ui.prepare(Rect::new(0, 0, 16, 6));
    assert!(!rendered(&ui).contains("baselinekept"));
    ui.prepare(Rect::default());
    ui.prepare(Rect::new(0, 0, 80, 24));
    assert!(rendered(&ui).contains("baselinekept"));
    assert_eq!(value(&ui, "stable", "same"), "baselinekept");
}

#[test]
fn complete_encoded_event_budget_refuses_growth_without_truncation() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        *fields = (0..17)
            .map(|i| Field {
                id: format!("f{i}"),
                label: format!("F{i}"),
                value: "\"".repeat(30600),
                ..Field::default()
            })
            .collect();
    }
    let mut ui = ui(view);
    let before = ui.forms.values().next().unwrap().values();
    let outcome = ui.input(InputEvent::Paste("\"".repeat(2000)));
    assert!(
        outcome
            .intents
            .iter()
            .all(|e| !matches!(e, AppEvent::Change(_)))
    );
    assert_eq!(before, ui.forms.values().next().unwrap().values());
}
#[test]
fn recovery_record_cap_refuses_ninth_draft_and_f2_inspects() {
    let mut ui = ui(form("0", "1", ""));
    for i in 0..8 {
        if i > 0 {
            ui.replace_view(form(&i.to_string(), "1", "")).unwrap();
        }
        ui.input(InputEvent::key(Key::Char('x')));
    }
    ui.replace_view(form("8", "1", "")).unwrap();
    let out = ui.input(InputEvent::key(Key::Char('x')));
    assert!(!out.intents.iter().any(|e| matches!(e, AppEvent::Change(_))));
    assert_eq!(value(&ui, "8", "1"), "");
    ui.toggle_recovery();
    assert!(ui.recovery_open());
    let mut b = Buffer::empty(ui.area);
    ui.paint(&mut b);
    assert!(ui.status_line().unwrap().contains("limit"));
}
#[test]
fn dirty_removed_fields_remain_in_snapshot() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields.push(Field {
            id: "second".into(),
            label: "Second".into(),
            value: "seed".into(),
            ..Field::default()
        });
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Tab));
    ui.input(InputEvent::key(Key::Char('!')));
    ui.replace_view(form("a", "1", "")).unwrap();
    assert_eq!(
        ui.recovery_values("a", "edit", "1").unwrap()["second"],
        "seed!"
    );
}
#[test]
fn choice_search_matches_labels_and_returns_explicit_value() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Choice;
        fields[0].choices = vec![
            ChoiceOption {
                id: "a".into(),
                label: "Alpha".into(),
                value: "raw-a".into(),
                disabled: false,
            },
            ChoiceOption {
                id: "b".into(),
                label: "Beta".into(),
                value: "raw-b".into(),
                disabled: false,
            },
        ];
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Enter));
    ui.input(InputEvent::key(Key::Char('b')));
    let out = ui.input(InputEvent::key(Key::Enter));
    assert!(out.intents.iter().any(|e| matches!(e, AppEvent::Change(_))));
    assert_eq!(value(&ui, "a", "1"), "raw-b");
}
#[test]
fn typed_validation_preserves_raw_intermediate_text() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Integer;
        fields[0].required = true;
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Char('-')));
    assert_eq!(value(&ui, "a", "1"), "-");
    assert!(
        !ui.input(ctrl(Key::Enter))
            .intents
            .iter()
            .any(|e| matches!(e, AppEvent::Submit(_)))
    );
    assert!(!ui.forms.values().next().unwrap().errors.is_empty());
}
fn integer_form(value: &str) -> AppView {
    let mut view = form("a", "1", value);
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Integer;
    }
    view
}
fn painted(ui: &UiEngine) -> String {
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    buffer.content.iter().map(|cell| cell.symbol()).collect()
}
#[test]
fn clean_refresh_with_new_value_clears_stale_local_validation_error() {
    let mut ui = ui(integer_form("abc"));
    ui.input(ctrl(Key::Enter));
    assert!(
        ui.forms
            .values()
            .next()
            .unwrap()
            .errors
            .contains_key("title")
    );
    assert!(painted(&ui).contains("Enter a whole number"));
    // Same clean value again: the error still describes what is shown.
    ui.replace_view(integer_form("abc")).unwrap();
    assert!(
        ui.forms
            .values()
            .next()
            .unwrap()
            .errors
            .contains_key("title")
    );
    ui.replace_view(integer_form("42")).unwrap();
    assert!(ui.forms.values().next().unwrap().errors.is_empty());
    assert!(!painted(&ui).contains("Enter a whole number"));
}
#[test]
fn removed_field_validation_error_does_not_return_with_the_field() {
    let mut ui = ui(integer_form("abc"));
    ui.input(ctrl(Key::Enter));
    assert!(
        ui.forms
            .values()
            .next()
            .unwrap()
            .errors
            .contains_key("title")
    );
    let mut without: AppView = integer_form("abc");
    if let Widget::Form { fields, .. } = &mut without.root {
        fields[0].id = "other".into();
    }
    ui.replace_view(without).unwrap();
    assert!(
        !ui.forms
            .values()
            .next()
            .unwrap()
            .errors
            .contains_key("title")
    );
    ui.replace_view(integer_form("abc")).unwrap();
    assert!(!painted(&ui).contains("Enter a whole number"));
}
#[test]
fn weighted_splits_collapse_to_focused_branch_and_report_grid_viewport() {
    let view:AppView=serde_json::from_value(json!({"revision":1,"root":{"kind":"weighted_split","id":"root","children":[{"widget":{"kind":"text","id":"text","title":"Text","text":"hello"},"weight":1,"min_size":20},{"widget":{"kind":"grid","id":"grid","width":100,"height":20,"cells":[],"cursor":[2,2]},"weight":2,"min_size":30}]}})).unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    let first = ui.prepare(Rect::new(0, 0, 80, 10));
    assert!(
        first
            .iter()
            .any(|e| matches!(e,AppEvent::Resize{widget,width:50,height:10}if widget=="grid"))
    );
    let hidden = ui.prepare(Rect::new(0, 0, 40, 10));
    assert!(
        hidden
            .iter()
            .any(|e| matches!(e,AppEvent::Resize{widget,width:0,height:0}if widget=="grid"))
    );
    let shown = ui.input(InputEvent::key(Key::Tab));
    assert!(
        shown
            .intents
            .iter()
            .any(|e| matches!(e,AppEvent::Resize{widget,width:40,height:10}if widget=="grid"))
    );
    assert_eq!(ui.cursor(), Some((2, 2)));
}
#[test]
fn tree_expand_multiselect_and_context_action_bindings_are_stable() {
    let view:AppView=serde_json::from_value(json!({"revision":1,"root":{"kind":"tree","id":"tree","title":"Tree","multiple":true,"items":[{"id":"p","label":"Parent","parent":null,"expanded":false},{"id":"c","label":"Child","parent":"p","binding":{"target":{"entity":"captured"}}}],"actions":[{"id":"remove","label":"Remove","binding":{"target":{"entity":"original"}}}]}})).unwrap();
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Right));
    ui.input(InputEvent::key(Key::Down));
    let selection = ui.input(InputEvent::key(Key::Char(' ')));
    assert!(
        selection
            .intents
            .iter()
            .any(|e| matches!(e,AppEvent::Select(s)if s.items==vec!["c"]))
    );
    let activate = ui.input(InputEvent::key(Key::Enter));
    assert!(
        activate
            .intents
            .iter()
            .any(|e| matches!(e,AppEvent::Activate(i)if i.binding.target["entity"]=="captured"))
    );
    ui.input(InputEvent::key(Key::Char(':')));
    let action = ui.input(InputEvent::key(Key::Enter));
    assert!(
        action
            .intents
            .iter()
            .any(|e| matches!(e,AppEvent::Action(i)if i.binding.target["entity"]=="original"))
    );
}
#[test]
fn required_field_caret_matches_marker_and_paste_rejection_is_visible() {
    let mut view = form("a", "1", &"x".repeat(FIELD_BYTES));
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].required = true;
    }
    let mut ui = ui(view);
    let before = value(&ui, "a", "1");
    ui.input(InputEvent::Paste("one byte".into()));
    assert_eq!(value(&ui, "a", "1"), before);
    assert!(ui.status_line().unwrap().contains("32 KiB"));
    let mut view = form("b", "2", "ab");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].required = true;
    }
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(5, 7, 50, 15));
    assert_eq!(ui.cursor(), Some((18, 8)));
}
#[test]
fn uppercase_ctrl_shift_z_redoes_and_scope_change_resends_viewports() {
    let mut ui = ui(form("a", "1", ""));
    ui.input(InputEvent::key(Key::Char('x')));
    ui.input(ctrl(Key::Char('z')));
    ui.input(InputEvent::Key {
        key: Key::Char('Z'),
        modifiers: Modifiers {
            ctrl: true,
            shift: true,
            alt: false,
        },
    });
    assert_eq!(value(&ui, "a", "1"), "x");
    let grid = |scope: &str| {
        serde_json::from_value::<AppView>(json!({"state_scope":scope,"revision":1,"root":{"kind":"grid","id":"g","width":20,"height":10,"cells":[],"cursor":null}})).unwrap()
    };
    ui.replace_view(grid("a")).unwrap();
    assert_eq!(ui.prepare(ui.area).len(), 1);
    assert!(ui.prepare(ui.area).is_empty());
    ui.replace_view(grid("b")).unwrap();
    assert_eq!(ui.prepare(ui.area).len(), 1);
    ui.reset_viewports();
    assert_eq!(ui.prepare(ui.area).len(), 1);
}
#[test]
fn repeated_widget_replacement_prunes_selection_and_scroll_state() {
    let mut ui = UiEngine::new(Theme::prism());
    for i in 0..100 {
        let view:AppView=serde_json::from_value(json!({"state_scope":format!("s{}",i/2),"revision":i,"root":{"kind":"list","id":format!("list{i}"),"title":"List","items":[{"id":"a","label":"A"}]}})).unwrap();
        ui.replace_view(view).unwrap();
        ui.input(InputEvent::key(Key::Down));
    }
    assert!(ui.selection.len() <= 16);
    assert!(ui.scopes.len() <= 8);
}
#[test]
fn diagnostics_are_bounded_and_cannot_inject_terminal_controls() {
    let mut ui = ui(form("a", "1", ""));
    ui.delivery_failed(format!("\x1b[31m\0{}", "界".repeat(10000)));
    let status = ui.status_line().unwrap();
    assert!(status.len() <= 8192);
    assert!(!status.chars().any(char::is_control));
    let result = AppEventResult {
        message: "\x1b[2Jbad".into(),
        field_errors: std::collections::BTreeMap::from([
            ("title".into(), "\x1b[0merr".into()),
            ("unknown".into(), "discard".into()),
        ]),
    };
    ui.acknowledge("a", "edit", "1", 0, &Default::default(), &result, false);
    assert!(!ui.status_line().unwrap().contains('\x1b'));
    let form = ui.forms.values().next().unwrap();
    assert!(!form.errors.contains_key("unknown"));
    assert!(!form.errors["title"].contains('\x1b'));
}
#[test]
fn removed_dirty_fields_are_recoverable_but_never_submitted_as_live_controls() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields.push(Field {
            id: "old".into(),
            label: "Old".into(),
            value: "old".into(),
            ..Field::default()
        });
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Tab));
    ui.input(InputEvent::key(Key::Char('!')));
    ui.replace_view(form("a", "1", "")).unwrap();
    assert_eq!(ui.recovery_count(), 1);
    let out = ui.input(ctrl(Key::Enter));
    let submission = out
        .intents
        .iter()
        .find_map(|e| {
            if let AppEvent::Submit(s) = e {
                Some(s)
            } else {
                None
            }
        })
        .unwrap();
    assert!(!submission.values.contains_key("old"));
    assert!(ui.discard_recovery("a", "edit", "1"));
    assert_eq!(value(&ui, "a", "1"), "");
    assert_eq!(ui.recovery_count(), 0);
}
#[test]
fn control_bearing_paste_is_rejected_before_editor_or_transport_changes() {
    let mut ui = ui(form("a", "1", "safe"));
    let result = ui.input(InputEvent::Paste("unsafe\x1b[2J".into()));
    assert_eq!(value(&ui, "a", "1"), "safe");
    assert!(
        !result
            .intents
            .iter()
            .any(|event| matches!(event, AppEvent::Change(_)))
    );
    assert!(ui.status_line().unwrap().contains("control characters"));
}
#[test]
fn accepted_integer_canonicalization_does_not_leave_a_false_dirty_draft() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Integer;
    }
    let mut ui = ui(view);
    ui.input(InputEvent::Paste(" 01 ".into()));
    let output = ui.input(ctrl(Key::Enter));
    let submission = output
        .intents
        .into_iter()
        .find_map(|e| {
            if let AppEvent::Submit(s) = e {
                Some(s)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(submission.values["title"], "1");
    ui.acknowledge(
        "a",
        "edit",
        "1",
        submission.draft_version,
        &submission.values,
        &AppEventResult::default(),
        true,
    );
    assert_eq!(value(&ui, "a", "1"), "1");
    assert_eq!(ui.dirty_records(), 0);
}
#[test]
fn choice_search_and_form_editors_share_one_undo_budget() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Choice;
        fields[0].choices = vec![ChoiceOption {
            id: "a".into(),
            label: "A".into(),
            value: "a".into(),
            disabled: false,
        }];
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Enter));
    for i in 0..100 {
        ui.input(ctrl(Key::Char('a')));
        ui.input(InputEvent::Paste(
            if i % 2 == 0 { "x" } else { "y" }.repeat(FIELD_BYTES),
        ));
        assert!(ui.history_bytes() <= HISTORY_BYTES);
    }
    assert_eq!(ui.popup.as_ref().unwrap().query.text().len(), FIELD_BYTES);
}
#[test]
fn searchable_choice_caret_matches_search_text_and_recovery_hides_it() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Choice;
        fields[0].choices = vec![ChoiceOption {
            id: "a".into(),
            label: "Alpha".into(),
            value: "a".into(),
            disabled: false,
        }];
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Enter));
    ui.input(InputEvent::key(Key::Char('a')));
    assert_eq!(ui.cursor(), Some((15, 8)));
    ui.input(InputEvent::key(Key::Tab));
    assert!(ui.popup.is_none());
    ui.toggle_recovery();
    assert!(ui.cursor().is_none());
}

#[test]
fn date_field_rejects_signed_components() {
    for bad in ["2024-+1-05", "+024-01-05", "2024-01-+5"] {
        let mut view = form("a", "1", bad);
        if let Widget::Form { fields, .. } = &mut view.root {
            fields[0].kind = FieldKind::Date;
        }
        let mut ui = ui(view);
        let out = ui.input(ctrl(Key::Enter));
        assert!(
            !out.intents.iter().any(|e| matches!(e, AppEvent::Submit(_))),
            "{bad} must not validate"
        );
    }
    assert!(valid_date("2024-02-29"));
}
#[test]
fn rechoosing_current_choice_emits_no_change_or_version_bump() {
    let mut view = form("a", "1", "raw-a");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Choice;
        fields[0].choices = vec![ChoiceOption {
            id: "a".into(),
            label: "Alpha".into(),
            value: "raw-a".into(),
            disabled: false,
        }];
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Enter));
    let out = ui.input(InputEvent::key(Key::Enter));
    assert!(!out.intents.iter().any(|e| matches!(e, AppEvent::Change(_))));
    assert_eq!(ui.forms.values().next().unwrap().version, 0);
}

#[test]
fn choice_popup_closes_when_form_instance_changes() {
    let mut first = form("a", "one", "raw-a");
    if let Widget::Form { fields, .. } = &mut first.root {
        fields[0].kind = FieldKind::Choice;
        fields[0].choices = vec![
            ChoiceOption {
                id: "a".into(),
                label: "Alpha".into(),
                value: "raw-a".into(),
                disabled: false,
            },
            ChoiceOption {
                id: "b".into(),
                label: "Beta".into(),
                value: "raw-b".into(),
                disabled: false,
            },
        ];
    }
    let mut ui = ui(first);
    ui.input(InputEvent::key(Key::Enter));
    assert!(ui.popup.is_some());

    let mut refreshed = form("a", "two", "raw-b");
    if let Widget::Form { fields, .. } = &mut refreshed.root {
        fields[0].kind = FieldKind::Choice;
        fields[0].choices = vec![
            ChoiceOption {
                id: "a".into(),
                label: "Alpha".into(),
                value: "raw-a".into(),
                disabled: false,
            },
            ChoiceOption {
                id: "b".into(),
                label: "Beta".into(),
                value: "raw-b".into(),
                disabled: false,
            },
        ];
    }
    ui.replace_view(refreshed).unwrap();
    assert!(ui.popup.is_none());
    let out = ui.input(InputEvent::key(Key::Enter));
    assert!(
        !out.intents
            .iter()
            .any(|event| matches!(event, AppEvent::Change(_)))
    );
    assert_eq!(value(&ui, "a", "two"), "raw-b");
}

#[test]
fn choice_popup_closes_when_field_becomes_uneditable() {
    for (disabled, read_only) in [(true, false), (false, true)] {
        let mut initial = form("a", "one", "raw-a");
        if let Widget::Form { fields, .. } = &mut initial.root {
            fields[0].kind = FieldKind::Choice;
            fields[0].choices = vec![ChoiceOption {
                id: "b".into(),
                label: "Beta".into(),
                value: "raw-b".into(),
                disabled: false,
            }];
        }
        let mut ui = ui(initial);
        ui.input(InputEvent::key(Key::Enter));
        assert!(ui.popup.is_some());

        let mut refreshed = form("a", "one", "raw-a");
        if let Widget::Form { fields, .. } = &mut refreshed.root {
            fields[0].kind = FieldKind::Choice;
            fields[0].disabled = disabled;
            fields[0].read_only = read_only;
            fields[0].choices = vec![ChoiceOption {
                id: "b".into(),
                label: "Beta".into(),
                value: "raw-b".into(),
                disabled: false,
            }];
        }
        ui.replace_view(refreshed).unwrap();
        assert!(ui.popup.is_none());
        let out = ui.input(InputEvent::key(Key::Enter));
        assert!(
            !out.intents
                .iter()
                .any(|event| matches!(event, AppEvent::Change(_)))
        );
        assert_eq!(value(&ui, "a", "one"), "raw-a");
    }
}

#[test]
fn rejected_edit_preserves_active_editor_history_cursor_and_version() {
    let mut ui = ui(form("8", "one", ""));
    assert!(
        ui.input(InputEvent::key(Key::Char('a')))
            .intents
            .iter()
            .any(|event| matches!(event, AppEvent::Change(_)))
    );
    ui.input(ctrl(Key::Char('z')));
    ui.set_external_recovery_usage(RECOVERY_RECORDS, 0);
    let before = ui.forms.values().next().unwrap().fields["title"].clone();
    let version = ui.forms.values().next().unwrap().version;
    let out = ui.input(InputEvent::key(Key::Char('b')));
    assert!(
        !out.intents
            .iter()
            .any(|event| matches!(event, AppEvent::Change(_)))
    );
    let state = ui.forms.values().next().unwrap();
    let editor = &state.fields["title"];
    assert_eq!(state.version, version);
    assert_eq!(editor.text(), before.text());
    assert_eq!(editor.cursor(), before.cursor());
    assert_eq!(editor.selection(), before.selection());
    assert_eq!(editor.history_bytes(), before.history_bytes());
}

#[test]
fn table_and_tree_paint_keep_row_order_and_parent_markers() {
    let table: AppView = serde_json::from_value(json!({
        "state_scope":"t",
        "revision":1,
        "root":{
            "kind":"table","id":"table","title":"Table",
            "columns":[{"id":"c","label":"C"}],
            "rows":[
                {"id":"z","cells":["first"]},
                {"id":"a","cells":["second"]}
            ]
        }
    }))
    .unwrap();
    let mut ui = ui(table);
    ui.input(InputEvent::key(Key::Down));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("second"));
    assert!(rendered.contains("> second") || rendered.contains(">second"));

    let tree: AppView = serde_json::from_value(json!({
        "state_scope":"t",
        "revision":1,
        "root":{
            "kind":"tree","id":"tree","title":"Tree",
            "items":[
                {"id":"p","label":"Parent","parent":null,"expanded":true},
                {"id":"c","label":"Child","parent":"p"}
            ]
        }
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(tree).unwrap();
    ui.prepare(Rect::new(0, 0, 30, 8));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Parent"));
    assert!(rendered.contains("Child"));
}

#[test]
fn single_line_selection_and_caret_stay_off_scrolled_helper_row() {
    let mut view = form("a", "1", "draft");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].helper = "helper text".into();
    }
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 40, 3));
    assert_eq!(ui.cursor(), None);

    ui.input(ctrl(Key::Char('a')));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 3));
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("helper text"));
    assert!(!rendered.contains("draft"));
}
#[test]
fn recovery_index_is_clamped_when_a_refresh_shrinks_recoveries() {
    let rendered = |ui: &UiEngine| {
        let mut buffer = Buffer::empty(ui.area);
        ui.paint(&mut buffer);
        buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    let mut ui = ui(form("a", "1", ""));
    ui.input(InputEvent::key(Key::Char('x')));
    ui.replace_view(form("a", "2", "")).unwrap();
    ui.input(InputEvent::key(Key::Char('y')));
    ui.replace_view(form("a", "3", "")).unwrap();
    assert_eq!(ui.recovery_count(), 2);
    ui.toggle_recovery();
    ui.input(InputEvent::key(Key::Right));
    assert_eq!(ui.recovery_index, 1);
    // The refresh makes draft a/2 current again, so only a/1 is recoverable.
    ui.replace_view(form("a", "2", "")).unwrap();
    assert_eq!(ui.recovery_count(), 1);
    assert_eq!(ui.recovery_index, 0);
    let screen = rendered(&ui);
    assert!(screen.contains("Record 1/1"), "{screen}");
    assert!(!screen.contains("No removed unsaved forms"));
    ui.input(ctrl(Key::Delete));
    assert_eq!(ui.recovery_count(), 0);
    assert!(ui.recovery_values("a", "edit", "1").is_none());
}

#[test]
fn status_and_diagnostics_neutralize_bidi_and_invisible_format_controls() {
    let mut ui = ui(form("a", "1", "safe"));
    ui.delivery_failed("bad\u{202e}override\u{2066}isolate");
    let status = ui.status_line().unwrap();
    assert!(status.contains('\u{FFFD}'));
    assert!(!status.chars().any(thegn_core::terminal_text::is_format));
    let result = AppEventResult {
        message: "done\u{202e}".into(),
        field_errors: std::collections::BTreeMap::from([
            ("title".into(), "err\u{2066}".into()),
        ]),
    };
    ui.acknowledge("a", "edit", "1", 0, &Default::default(), &result, false);
    assert!(
        !ui.status_line()
            .unwrap()
            .chars()
            .any(thegn_core::terminal_text::is_format)
    );
    let state = ui.forms.values().next().unwrap();
    assert!(
        !state.errors["title"]
            .chars()
            .any(thegn_core::terminal_text::is_format)
    );
    let mut refreshed = form("a", "1", "safe");
    refreshed.status = "ready\u{202e}".into();
    ui.replace_view(refreshed).unwrap();
    ui.clear_message();
    let status = ui.status_line().unwrap();
    assert!(!status.chars().any(thegn_core::terminal_text::is_format));
    assert!(status.contains('\u{FFFD}'));
}

#[test]
fn painted_plugin_text_neutralizes_format_controls() {
    let mut view = form("a", "1", "draft\u{202e}");
    if let Widget::Form {
        title,
        fields,
        submit,
        ..
    } = &mut view.root
    {
        *title = "Edit\u{2066}title".into();
        fields[0].label = "Title\u{200b}".into();
        fields[0].helper = "help\u{2060}text".into();
        fields[0].error = "bad\u{202e}".into();
        *submit = "Save\u{202e}".into();
    }
    let ui = ui(view);
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains('\u{FFFD}'));
    assert!(!rendered.chars().any(thegn_core::terminal_text::is_format));
}

#[test]
fn disabled_action_status_message_is_bounded_and_sanitized() {
    let reason = format!("blocked\n\u{202e}{}", "x".repeat(9000));
    let view: AppView = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{
            "kind":"actions",
            "id":"acts",
            "actions":[{
                "id":"go",
                "label":"Go",
                "disabled":true,
                "disabled_reason":reason
            }]
        }
    }))
    .unwrap();
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Char(':')));
    ui.input(InputEvent::key(Key::Enter));
    let status = ui.status_line().unwrap();
    assert!(status.len() <= 8192);
    assert!(!status.chars().any(char::is_control));
    assert!(!status.chars().any(thegn_core::terminal_text::is_format));
    assert!(status.starts_with("blocked"));
}

#[test]
fn grid_paste_normalizes_carriage_returns_like_editors() {
    let view: AppView = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{"kind":"grid","id":"grid","width":4,"height":2,"cells":[],"cursor":null}
    }))
    .unwrap();
    let mut ui = ui(view);
    let out = ui.input(InputEvent::Paste("one\r\ntwo\rthree".into()));
    let paste = out
        .intents
        .into_iter()
        .find_map(|event| {
            if let AppEvent::Paste { text, .. } = event {
                Some(text)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(paste, "one\ntwo\nthree");
    assert!(!paste.contains('\r'));
}

#[test]
fn grid_painting_preserves_validated_cell_footprints_and_bounds() {
    let view: AppView = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{
            "kind":"grid",
            "id":"grid",
            "width":4,
            "height":1,
            "cells":[
                {"x":1,"y":0,"span":{"text":"B","role":"Default"}},
                {"x":0,"y":0,"span":{"text":"A\u{200b}","role":"Default"}},
                {"x":3,"y":0,"span":{"text":"C\u{200b}","role":"Default"}}
            ],
            "cursor":null
        }
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 4, 1));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let row = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert_eq!(row, "AB C");
}

#[test]
fn grid_painting_long_format_control_expansion_stays_within_cell_footprint() {
    let text = format!("A{}", "\u{200b}".repeat(65534));
    let view: AppView = serde_json::from_value(json!({
        "state_scope":"a",
        "revision":1,
        "root":{
            "kind":"grid",
            "id":"grid",
            "width":4,
            "height":1,
            "cells":[{"x":1,"y":0,"span":{"text":text,"role":"Default"}}],
            "cursor":null
        }
    }))
    .unwrap();
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 4, 1));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let row = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert_eq!(row, " A  ");
}

#[test]
fn format_controlled_label_and_value_keep_caret_and_selection_aligned() {
    let mut view = form("a", "1", "ab\u{200b}c");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].label = "Title\u{200b}".into();
    }
    let mut ui = ui(view);
    assert_eq!(ui.cursor(), Some((20, 8)));
    ui.input(ctrl(Key::Char('a')));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    assert_eq!(buffer.cell((16, 8)).unwrap().symbol(), "a");
    assert_eq!(buffer.cell((17, 8)).unwrap().symbol(), "b");
    assert_eq!(buffer.cell((18, 8)).unwrap().symbol(), "\u{FFFD}");
    assert_eq!(buffer.cell((19, 8)).unwrap().symbol(), "c");
    let accent = ui.theme.color(tg_kit::Tok::Accent);
    assert_ne!(buffer.cell((15, 8)).unwrap().bg, accent);
    for x in 16..20 {
        assert_eq!(buffer.cell((x, 8)).unwrap().bg, accent);
    }
    assert_eq!(value(&ui, "a", "1"), "ab\u{200b}c");
}

#[test]
fn narrow_viewport_scrolls_format_controlled_caret_with_rendered_text() {
    let mut view = form("a", "1", "a\u{200b}\u{200b}b");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].label = "T".into();
    }
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 10, 4));
    assert_eq!(ui.cursor(), Some((8, 1)));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    assert_eq!(buffer.cell((6, 1)).unwrap().symbol(), "\u{FFFD}");
    assert_eq!(buffer.cell((7, 1)).unwrap().symbol(), "b");
    assert_eq!(buffer.cell((8, 1)).unwrap().symbol(), " ");
    assert_eq!(value(&ui, "a", "1"), "a\u{200b}\u{200b}b");
}

#[test]
fn multiline_selection_and_caret_follow_rendered_format_controls() {
    let mut view = form("a", "1", "a\u{200b}\u{200b}\u{200b}b\nwxyz");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].multiline = true;
    }
    let mut ui = UiEngine::new(Theme::prism());
    ui.replace_view(view).unwrap();
    ui.prepare(Rect::new(0, 0, 7, 6));
    ui.input(InputEvent::key(Key::Up));
    ui.input(InputEvent::Key {
        key: Key::Right,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::NONE
        },
    });
    assert_eq!(ui.cursor(), Some((5, 2)));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    assert_eq!(buffer.cell((3, 2)).unwrap().symbol(), "\u{FFFD}");
    assert_eq!(buffer.cell((4, 2)).unwrap().symbol(), "b");
    assert_eq!(
        buffer.cell((4, 2)).unwrap().bg,
        ui.theme.color(tg_kit::Tok::Accent)
    );
    assert_ne!(
        buffer.cell((3, 2)).unwrap().bg,
        ui.theme.color(tg_kit::Tok::Accent)
    );
    assert_eq!(value(&ui, "a", "1"), "a\u{200b}\u{200b}\u{200b}b\nwxyz");
}

#[test]
fn choice_search_caret_and_selection_follow_rendered_query() {
    let mut view = form("a", "1", "");
    if let Widget::Form { fields, .. } = &mut view.root {
        fields[0].kind = FieldKind::Choice;
        fields[0].choices = vec![ChoiceOption {
            id: "a".into(),
            label: "Alpha".into(),
            value: "raw-a".into(),
            disabled: false,
        }];
    }
    let mut ui = ui(view);
    ui.input(InputEvent::key(Key::Enter));
    ui.input(InputEvent::Paste("a\u{200b}".into()));
    assert_eq!(ui.cursor(), Some((16, 8)));
    ui.input(ctrl(Key::Char('a')));
    let mut buffer = Buffer::empty(ui.area);
    ui.paint(&mut buffer);
    let accent = ui.theme.color(tg_kit::Tok::Accent);
    assert_eq!(buffer.cell((14, 8)).unwrap().symbol(), "a");
    assert_eq!(buffer.cell((15, 8)).unwrap().symbol(), "\u{FFFD}");
    assert_eq!(buffer.cell((14, 8)).unwrap().bg, accent);
    assert_eq!(buffer.cell((15, 8)).unwrap().bg, accent);
}
