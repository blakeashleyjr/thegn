use super::*;
use crate::ui::painter::TextRun;
use crate::ui::testkit::Harness;

/// The host's widget gallery fixture (`thegn plugin preview --gallery`).
const GALLERY: &str = include_str!("../../../../../crates/thegn-host/src/cmd/plugin/gallery.json");

fn gallery() -> AppView {
    let fixture: Value = serde_json::from_str(GALLERY).expect("the gallery fixture is JSON");
    AppView::from_value(&fixture["view"])
}

fn wide() -> Rect {
    Rect::new(0.0, 0.0, 1400.0, 700.0)
}

/// Draw `view` and return every text run, in paint order.
fn paint(h: &mut Harness, view: &AppView, st: &mut AppViewState, rect: Rect) -> Vec<TextRun> {
    let mut trace = Vec::new();
    h.list.clear();
    h.regions.clear();
    {
        let mut p = Painter::new(
            1,
            &h.tokens,
            &h.ix,
            &mut h.cache,
            &mut h.text,
            &mut h.atlas,
            &mut h.list,
            &mut h.regions,
            None,
        )
        .with_trace(Some(&mut trace));
        draw(&mut p, rect, view, st);
    }
    trace
}

fn texts(trace: &[TextRun]) -> Vec<&str> {
    trace.iter().map(|t| t.text.as_str()).collect()
}

/// The middle of the band a text run was drawn in.
fn at(trace: &[TextRun], text: &str) -> (f32, f32) {
    let t = trace
        .iter()
        .find(|t| t.text == text)
        .unwrap_or_else(|| panic!("{text:?} is drawn: {:?}", texts(trace)));
    (t.x + t.w / 2.0, t.y + 2.0)
}

fn kinds(w: &Widget, out: &mut Vec<&'static str>) {
    out.push(match w {
        Widget::Split { .. } => "split",
        Widget::List { .. } => "list",
        Widget::Text { .. } => "text",
        Widget::Form { .. } => "form",
        Widget::Table { .. } => "table",
        Widget::Tree { .. } => "tree",
        Widget::Actions { .. } => "actions",
        Widget::Confirm { .. } => "confirm",
        Widget::Progress { .. } => "progress",
        Widget::Unsupported { .. } => "unsupported",
    });
    if let Widget::Split { children, .. } = w {
        for (_, c) in children {
            kinds(c, out);
        }
    }
}

#[test]
fn the_gallery_fixture_renders_every_widget_and_its_text() {
    let view = gallery();
    let mut k = Vec::new();
    kinds(&view.root, &mut k);
    assert_eq!(
        k,
        ["split", "tree", "form", "table"],
        "no fallback in the gallery"
    );
    let Widget::Split { children, .. } = &view.root else {
        unreachable!()
    };
    assert_eq!(
        children.iter().map(|(w, _)| *w).collect::<Vec<_>>(),
        [1, 2, 2],
        "a weighted split keeps its weights"
    );
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let trace = paint(&mut h, &view, &mut st, wide());
    let drawn = texts(&trace);
    for want in [
        "LOCATIONS",
        "Saved locations",
        "Berlin",
        "Tokyo",
        "Compare selection",
        "GRAPHEME EDITOR",
        "Name *",
        "Caf\u{e9} \u{1f469}\u{200d}\u{1f4bb}",
        "First line",
        "Second line",
        "\u{25c2} Metric \u{25b8}",
        "On",
        "Save locally",
        "FORECAST",
        "Local day",
        "High \u{b0}C",
        "Monday",
        "23",
        "Inspect",
        "Unavailable",
        "Synthetic fixture \u{b7} no accounts or network",
    ] {
        assert!(drawn.contains(&want), "{want:?} is drawn: {drawn:?}");
    }
    assert_eq!(
        st.focus(),
        Some(&Stop::Rows("navigation".into())),
        "focus starts on the first stop"
    );
}

#[test]
fn the_gallery_answers_the_keyboard() {
    let view = gallery();
    let mut st = AppViewState::default();
    assert_eq!(
        AppViewState::stops(&view),
        [
            Stop::Rows("navigation".into()),
            Stop::Action("navigation".into(), "compare".into()),
            Stop::Field("editor".into(), "name".into()),
            Stop::Field("editor".into(), "notes".into()),
            Stop::Field("editor".into(), "units".into()),
            Stop::Field("editor".into(), "enabled".into()),
            Stop::Submit("editor".into()),
            Stop::Rows("forecast".into()),
            Stop::Action("forecast".into(), "inspect".into()),
        ],
        "reading order; the disabled action is not a stop"
    );
    // The tree: move, select several (it is `multiple`), fold, activate.
    assert_eq!(st.key(&view, OKey::Down), None);
    assert_eq!(
        st.key(&view, OKey::Space),
        Some(AppEvent::Select {
            widget: "navigation".into(),
            items: vec!["berlin".into()]
        })
    );
    st.key(&view, OKey::Down);
    assert_eq!(
        st.key(&view, OKey::Space),
        Some(AppEvent::Select {
            widget: "navigation".into(),
            items: vec!["berlin".into(), "tokyo".into()]
        })
    );
    assert_eq!(
        st.key(&view, OKey::Enter),
        Some(AppEvent::Activate {
            widget: "navigation".into(),
            item: "tokyo".into()
        })
    );
    st.key(&view, OKey::Top);
    assert_eq!(
        st.key(&view, OKey::Left),
        Some(AppEvent::Expand {
            widget: "navigation".into(),
            node: "group".into(),
            expanded: false
        })
    );
    st.key(&view, OKey::Bottom);
    assert_eq!(
        st.cursor("navigation"),
        0,
        "a folded branch hides its children"
    );
    // The action, then the form: type, erase, step a choice, flip a toggle.
    st.key(&view, OKey::Tab);
    assert_eq!(
        st.key(&view, OKey::Enter),
        Some(AppEvent::Action {
            widget: "navigation".into(),
            action: "compare".into()
        })
    );
    st.key(&view, OKey::Tab);
    assert_eq!(
        st.key(&view, OKey::Edit(Edit::Insert("!".into()))),
        Some(AppEvent::Edit {
            widget: "editor".into(),
            field: "name".into(),
            value: "Caf\u{e9} \u{1f469}\u{200d}\u{1f4bb}!".into()
        })
    );
    st.key(&view, OKey::Edit(Edit::Backspace));
    st.key(&view, OKey::Tab);
    assert!(
        matches!(st.key(&view, OKey::Enter), Some(AppEvent::Edit { value, .. }) if value == "First line\nSecond line\n"),
        "Enter in a multiline field is a line break"
    );
    st.key(&view, OKey::Tab);
    assert_eq!(
        st.key(&view, OKey::Right),
        Some(AppEvent::Edit {
            widget: "editor".into(),
            field: "units".into(),
            value: "imperial".into()
        })
    );
    st.key(&view, OKey::Tab);
    assert_eq!(
        st.key(&view, OKey::Space),
        Some(AppEvent::Edit {
            widget: "editor".into(),
            field: "enabled".into(),
            value: "false".into()
        })
    );
    st.key(&view, OKey::BackTab);
    st.key(&view, OKey::BackTab);
    st.key(&view, OKey::BackTab);
    assert_eq!(
        st.key(&view, OKey::Enter),
        Some(AppEvent::Submit {
            widget: "editor".into(),
            values: vec![
                ("name".into(), "Caf\u{e9} \u{1f469}\u{200d}\u{1f4bb}".into()),
                ("notes".into(), "First line\nSecond line\n".into()),
                ("units".into(), "imperial".into()),
                ("enabled".into(), "false".into()),
            ]
        }),
        "Enter in a single-line field submits every current value"
    );
    // Tab wraps from the last stop to the first (focus is on `name`, stop 2).
    for _ in 0..7 {
        st.key(&view, OKey::Tab);
    }
    assert_eq!(st.focus(), Some(&Stop::Rows("navigation".into())));
}

#[test]
fn the_gallery_answers_the_pointer() {
    let view = gallery();
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let trace = paint(&mut h, &view, &mut st, wide());
    let (x, y) = at(&trace, "Tokyo");
    assert_eq!(
        st.click(&view, x, y),
        Some(AppEvent::Select {
            widget: "navigation".into(),
            items: vec!["tokyo".into()]
        })
    );
    let (x, y) = at(&trace, "Monday");
    assert_eq!(
        st.click(&view, x, y),
        Some(AppEvent::Select {
            widget: "forecast".into(),
            items: vec!["day-1".into()]
        })
    );
    assert_eq!(
        st.focus(),
        Some(&Stop::Rows("forecast".into())),
        "a click focuses"
    );
    let (x, y) = at(&trace, "On");
    assert_eq!(
        st.click(&view, x, y),
        Some(AppEvent::Edit {
            widget: "editor".into(),
            field: "enabled".into(),
            value: "false".into()
        })
    );
    let (x, y) = at(&trace, "Inspect");
    assert_eq!(
        st.click(&view, x, y),
        Some(AppEvent::Action {
            widget: "forecast".into(),
            action: "inspect".into()
        })
    );
    let (x, y) = at(&trace, "Unavailable");
    assert_eq!(st.click(&view, x, y), None, "a disabled action is inert");
    let (x, y) = at(&trace, "Save locally");
    assert!(
        matches!(st.click(&view, x, y), Some(AppEvent::Submit { widget, .. }) if widget == "editor")
    );
    let (x, y) = at(&trace, "\u{25be}");
    assert_eq!(
        st.click(&view, x, y),
        Some(AppEvent::Expand {
            widget: "navigation".into(),
            node: "group".into(),
            expanded: false
        })
    );
    let trace = paint(&mut h, &view, &mut st, wide());
    assert!(
        !texts(&trace).contains(&"Berlin"),
        "the folded branch is not drawn"
    );
    assert!(texts(&trace).contains(&"\u{25b8}"));
    assert_eq!(st.click(&view, -5.0, -5.0), None, "outside every target");
}

const ODD: &str = r#"{
  "revision": 7,
  "status": "bad\u001b[2Jstatus",
  "root": {"kind": "weighted_split", "id": "root", "vertical": true, "children": [
    {"weight": 0, "widget": {"kind": "grid", "id": "g", "width": 2, "height": 2, "cells": []}},
    {"weight": 1, "widget": {"kind": "presentation", "id": "pr", "title": "Heads up", "message": "details", "state": "error"}},
    {"weight": 1, "widget": {"kind": "sparkline", "id": "s"}},
    {"weight": 1, "widget": {"id": "nokind"}},
    {"weight": 1, "widget": 42},
    {"weight": 1},
    {"weight": 1, "widget": {"kind": "split", "id": "empty", "children": []}},
    {"weight": 1, "widget": {"kind": "tree", "id": "cycle", "title": "Cycle", "items": [
      {"id": "a", "label": "A", "parent": "b", "expanded": true},
      {"id": "b", "label": "B", "parent": "a", "expanded": true},
      {"id": "c", "label": "C", "parent": "missing"}
    ]}},
    {"weight": 1, "widget": {"kind": "table", "id": "ragged", "title": "", "columns": [{"id": "x", "label": "X", "width": 0}],
      "rows": [{"id": "r1", "cells": []}, {"id": "r2", "cells": ["1", "2", "3"]}]}},
    {"weight": 1, "widget": {"kind": "progress", "id": "p", "label": "Copying", "current": 5, "total": 0, "cancel": null}},
    {"weight": 1, "widget": {"kind": "form", "id": "f", "title": "F", "submit": "", "fields": [
      {"id": "n", "label": "N", "kind": "integer", "value": ""},
      {"id": "c", "label": "C", "kind": "choice", "value": "", "choices": []},
      {"id": "x", "label": "X", "kind": "future_kind", "value": "v"}
    ]}}
  ]}
}"#;

fn deep(levels: usize) -> String {
    let mut s = r#"{"kind": "text", "id": "leaf", "title": "", "text": "deep"}"#.to_string();
    for i in 0..levels {
        s = format!(r#"{{"kind": "split", "id": "d{i}", "children": [{s}]}}"#);
    }
    format!(r#"{{"revision": 1, "root": {s}}}"#)
}

#[test]
fn unsupported_and_malformed_widgets_draw_a_labelled_fallback_and_never_panic() {
    let view = AppView::from_json(ODD).expect("JSON");
    assert_eq!(
        view.status, "bad[2Jstatus",
        "control characters are dropped"
    );
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let trace = paint(&mut h, &view, &mut st, Rect::new(0.0, 0.0, 900.0, 2400.0));
    let drawn = texts(&trace);
    for want in [
        "Unsupported widget: grid (g)",
        "Unsupported widget: presentation (pr)",
        "Heads up: details",
        "Unsupported widget: sparkline (s)",
        "Unsupported widget: (no kind) (nokind)",
        "Unsupported widget: (no kind)",
        "C",
    ] {
        assert!(drawn.contains(&want), "{want:?} is drawn: {drawn:?}");
    }
    assert!(
        !drawn.contains(&"A") && !drawn.contains(&"B"),
        "a parent cycle is not followed"
    );
    assert!(AppView::from_json("not json").is_err());
    // Sixteen splits: `d15` is the root (depth 0), so `d2` sits at depth 13.
    let deep = AppView::from_json(&deep(MAX_DEPTH + 4)).expect("JSON");
    let trace = paint(&mut h, &deep, &mut AppViewState::default(), wide());
    assert!(
        texts(&trace).contains(&"Unsupported widget: split (d2)"),
        "nesting past the limit is a fallback: {:?}",
        texts(&trace)
    );
    // Any key and any click, at any size, on any of them: no panic.
    let keys = [
        OKey::Tab,
        OKey::BackTab,
        OKey::Up,
        OKey::Down,
        OKey::Left,
        OKey::Right,
        OKey::PageUp,
        OKey::PageDown,
        OKey::Top,
        OKey::Bottom,
        OKey::Space,
        OKey::Enter,
        OKey::Close,
        OKey::Edit(Edit::Insert("-4a\u{7}".into())),
        OKey::Edit(Edit::Backspace),
    ];
    for v in [&view, &deep, &gallery()] {
        let mut st = AppViewState::default();
        for size in [0.0, 1.0, 7.0, 60.0, 333.0] {
            paint(&mut h, v, &mut st, Rect::new(0.0, 0.0, size, size));
            for _ in 0..12 {
                for k in &keys {
                    st.key(v, k.clone());
                }
            }
            for i in 0..20 {
                let f = i as f32 * 17.0;
                st.click(v, f, f);
            }
        }
    }
}

#[test]
fn an_integer_field_takes_only_a_number() {
    let view = AppView::from_json(ODD).expect("JSON");
    let mut st = AppViewState {
        focus: Some(Stop::Field("f".into(), "n".into())),
        ..AppViewState::default()
    };
    assert_eq!(
        st.key(&view, OKey::Edit(Edit::Insert("-4a\u{7}2".into()))),
        Some(AppEvent::Edit {
            widget: "f".into(),
            field: "n".into(),
            value: "-42".into()
        })
    );
    assert_eq!(st.key(&view, OKey::Edit(Edit::Insert("x".into()))), None);
    st.focus = Some(Stop::Field("f".into(), "c".into()));
    assert_eq!(
        st.key(&view, OKey::Right),
        None,
        "a choice with no options stays put"
    );
}

#[test]
fn progress_confirm_list_and_text_draw_and_answer() {
    let view = AppView::from_json(
        r#"{"revision": 1, "status": "", "root": {"kind": "split", "id": "r", "vertical": true, "children": [
          {"kind": "progress", "id": "p", "label": "Indexing", "current": 3, "total": 10,
           "cancel": {"id": "stop", "label": "Stop"}},
          {"kind": "confirm", "id": "c", "message": "Delete the cache?", "accept": "Delete"},
          {"kind": "list", "id": "l", "title": "Recent", "items": [{"id": "one", "label": "One"}, {"id": "two", "label": "Two", "depth": 1}]},
          {"kind": "text", "id": "t", "title": "About", "text": "Line one\nLine two"},
          {"kind": "actions", "id": "a", "actions": [{"id": "go", "label": "Go"}]}
        ]}}"#,
    )
    .expect("JSON");
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let trace = paint(&mut h, &view, &mut st, Rect::new(0.0, 0.0, 600.0, 900.0));
    let drawn = texts(&trace);
    for want in [
        "Indexing",
        "3/10",
        "Stop",
        "Delete the cache?",
        "Delete",
        "RECENT",
        "One",
        "Two",
        "ABOUT",
        "Line one",
        "Line two",
        "Go",
    ] {
        assert!(drawn.contains(&want), "{want:?} is drawn: {drawn:?}");
    }
    let (x, y) = at(&trace, "Stop");
    assert_eq!(
        st.click(&view, x, y),
        Some(AppEvent::Cancel { widget: "p".into() })
    );
    st.key(&view, OKey::Tab);
    assert_eq!(st.focus(), Some(&Stop::Accept("c".into())));
    assert_eq!(
        st.key(&view, OKey::Enter),
        Some(AppEvent::Confirm { widget: "c".into() })
    );
    st.key(&view, OKey::Tab);
    st.key(&view, OKey::Down);
    assert_eq!(
        st.key(&view, OKey::Enter),
        Some(AppEvent::Activate {
            widget: "l".into(),
            item: "two".into()
        })
    );
    let (x, y) = at(&trace, "Go");
    assert_eq!(
        st.click(&view, x, y),
        Some(AppEvent::Action {
            widget: "a".into(),
            action: "go".into()
        })
    );
}

#[test]
fn a_new_revision_without_the_focused_stop_moves_focus_to_the_first() {
    let view = gallery();
    let mut st = AppViewState::default();
    st.key(&view, OKey::BackTab);
    assert_eq!(
        st.focus(),
        Some(&Stop::Action("forecast".into(), "inspect".into()))
    );
    let next = AppView::from_json(
        r#"{"revision": 2, "root": {"kind": "confirm", "id": "only", "message": "m", "accept": "ok"}}"#,
    )
    .expect("JSON");
    st.key(&next, OKey::Close);
    assert_eq!(st.focus(), Some(&Stop::Accept("only".into())));
}

fn view_of(json: &str) -> AppView {
    AppView::from_json(json).expect("JSON")
}

fn card() -> Rect {
    Rect::new(0.0, 0.0, 400.0, 200.0)
}

#[test]
fn input_acts_only_on_the_view_that_was_drawn() {
    let on = view_of(
        r#"{"revision": 1, "root": {"kind": "actions", "id": "a", "actions": [{"id": "stop", "label": "Stop"}]}}"#,
    );
    let off = view_of(
        r#"{"revision": 2, "root": {"kind": "actions", "id": "a", "actions": [{"id": "stop", "label": "Stop", "disabled": true}]}}"#,
    );
    let gone =
        view_of(r#"{"revision": 2, "root": {"kind": "actions", "id": "a", "actions": []}}"#);
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let trace = paint(&mut h, &on, &mut st, card());
    let (x, y) = at(&trace, "Stop");
    // Revision 2 has arrived and is not drawn yet: the old rectangle is
    // aimed at nothing.
    assert_eq!(st.click(&off, x, y), None, "disabled in revision 2");
    assert_eq!(st.click(&gone, x, y), None, "removed in revision 2");
    assert_eq!(st.key(&off, OKey::Enter), None);
    assert_eq!(st.key(&gone, OKey::Enter), None);
    assert!(
        matches!(st.click(&on, x, y), Some(AppEvent::Action { action, .. }) if action == "stop"),
        "the view that was drawn still answers"
    );
    // Once drawn, the new revision has no button there.
    paint(&mut h, &off, &mut st, card());
    assert_eq!(st.click(&off, x, y), None);
    paint(&mut h, &gone, &mut st, card());
    assert_eq!(st.click(&gone, x, y), None);
}

#[test]
fn a_changed_confirmation_is_not_accepted_by_a_click_on_the_old_one() {
    let ask = |what: &str, revision: u32| {
        view_of(&format!(
            r#"{{"revision": {revision}, "root": {{"kind": "confirm", "id": "c", "message": "{what}", "accept": "Delete"}}}}"#
        ))
    };
    let (first, second) = (
        ask("Delete the cache?", 1),
        ask("Delete the whole project?", 2),
    );
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let trace = paint(&mut h, &first, &mut st, card());
    let (x, y) = at(&trace, "Delete");
    assert_eq!(st.click(&second, x, y), None, "another question, not drawn");
    assert_eq!(st.key(&second, OKey::Enter), None);
    let trace = paint(&mut h, &second, &mut st, card());
    let (x, y) = at(&trace, "Delete");
    assert_eq!(
        st.click(&second, x, y),
        Some(AppEvent::Confirm { widget: "c".into() })
    );
}

#[test]
fn a_reordered_list_does_not_aim_a_click_at_another_row() {
    let list = |items: &str, revision: u32| {
        view_of(&format!(
            r#"{{"revision": {revision}, "root": {{"kind": "list", "id": "l", "title": "L", "items": [{items}]}}}}"#
        ))
    };
    let one = r#"{"id": "one", "label": "One"}"#;
    let two = r#"{"id": "two", "label": "Two"}"#;
    let (before, after) = (
        list(&format!("{one},{two}"), 1),
        list(&format!("{two},{one}"), 2),
    );
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let trace = paint(&mut h, &before, &mut st, card());
    let (x, y) = at(&trace, "Two");
    assert_eq!(st.click(&after, x, y), None, "reordered, not drawn yet");
    let trace = paint(&mut h, &after, &mut st, card());
    assert_eq!(
        st.click(&after, x, y),
        Some(AppEvent::Select {
            widget: "l".into(),
            items: vec!["one".into()]
        }),
        "the row painted there now is One"
    );
    let (x, y) = at(&trace, "Two");
    assert_eq!(
        st.click(&after, x, y),
        Some(AppEvent::Select {
            widget: "l".into(),
            items: vec!["two".into()]
        })
    );
}

fn account_form(scope: &str, instance: &str, value: &str, revision: u32) -> AppView {
    view_of(&format!(
        r#"{{"revision": {revision}, "state_scope": "{scope}", "root": {{"kind": "form", "id": "f", "instance": "{instance}", "title": "Account", "submit": "Save", "fields": [{{"id": "name", "label": "Name", "kind": "text", "value": "{value}"}}]}}}}"#
    ))
}

#[test]
fn edits_stay_with_their_state_scope_and_form_instance() {
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let a1 = account_form("account-a", "one", "Ann", 1);
    paint(&mut h, &a1, &mut st, card());
    assert_eq!(
        st.key(&a1, OKey::Edit(Edit::Insert("x".into()))),
        Some(AppEvent::Edit {
            widget: "f".into(),
            field: "name".into(),
            value: "Annx".into()
        })
    );
    // A new revision of the same scope and instance keeps the edit.
    let a2 = account_form("account-a", "one", "Ann", 2);
    paint(&mut h, &a2, &mut st, card());
    assert_eq!(st.value(&a2, "f", "name").as_deref(), Some("Annx"));
    // Another account, same widget and field ids: its own value, and what is
    // submitted is its own.
    let b = account_form("account-b", "one", "Bob", 3);
    paint(&mut h, &b, &mut st, card());
    assert_eq!(st.value(&b, "f", "name").as_deref(), Some("Bob"));
    assert_eq!(
        st.key(&b, OKey::Enter),
        Some(AppEvent::Submit {
            widget: "f".into(),
            values: vec![("name".into(), "Bob".into())]
        })
    );
    // Back in the first scope nothing of the old edit is left.
    paint(&mut h, &a1, &mut st, card());
    assert_eq!(st.value(&a1, "f", "name").as_deref(), Some("Ann"));
    // A replacement form instance in one scope starts from the plugin's value.
    st.key(&a1, OKey::Edit(Edit::Insert("y".into())));
    let c = account_form("account-a", "two", "Cy", 4);
    paint(&mut h, &c, &mut st, card());
    assert_eq!(st.value(&c, "f", "name").as_deref(), Some("Cy"));
    assert_eq!(
        st.key(&c, OKey::Enter),
        Some(AppEvent::Submit {
            widget: "f".into(),
            values: vec![("name".into(), "Cy".into())]
        })
    );
}

#[test]
fn controls_stay_inside_their_widget_and_a_hidden_confirmation_cannot_be_accepted() {
    let mut h = Harness::new(1.0);
    let side_by_side = view_of(
        r#"{"revision": 1, "root": {"kind": "split", "id": "s", "children": [
          {"kind": "confirm", "id": "c", "message": "Sure?", "accept": "Yes, delete everything for good"},
          {"kind": "text", "id": "t", "title": "", "text": "Neighbour"}]}}"#,
    );
    let rect = Rect::new(0.0, 0.0, 300.0, 200.0);
    let mut st = AppViewState::default();
    paint(&mut h, &side_by_side, &mut st, rect);
    let accept = st
        .targets
        .iter()
        .find(|(_, t)| matches!(t, Target::Stop(Stop::Accept(_))))
        .map(|(r, _)| *r)
        .expect("the accept button is drawn");
    assert!(
        accept.x >= 0.0 && accept.x + accept.w <= 150.0,
        "the button stays in the confirmation's half: {accept:?}"
    );
    let y = accept.y + accept.h / 2.0;
    assert_eq!(
        st.click(&side_by_side, 200.0, y),
        None,
        "a press over the neighbour is not the confirmation's"
    );
    // Whatever the width, no target leaves the rectangle the view was given.
    for w in [40.0, 90.0, 140.0, 220.0] {
        let rect = Rect::new(10.0, 5.0, w, 300.0);
        for v in [gallery(), side_by_side.clone()] {
            let mut st = AppViewState::default();
            paint(&mut h, &v, &mut st, rect);
            for (r, t) in &st.targets {
                assert!(
                    r.x >= rect.x - 0.01
                        && r.y >= rect.y - 0.01
                        && r.x + r.w <= rect.x + rect.w + 0.01
                        && r.y + r.h <= rect.y + rect.h + 0.01,
                    "{t:?} at {r:?} is outside {rect:?}"
                );
            }
        }
    }
    // A confirmation too short for its prompt and button draws neither, and
    // so cannot be accepted from the keyboard either.
    let confirm = view_of(
        r#"{"revision": 1, "root": {"kind": "confirm", "id": "c", "message": "Delete?", "accept": "Yes"}}"#,
    );
    let mut st = AppViewState::default();
    paint(&mut h, &confirm, &mut st, Rect::new(0.0, 0.0, 300.0, 30.0));
    assert!(st.targets.is_empty(), "no button was drawn");
    assert_eq!(st.focus(), None);
    assert_eq!(st.key(&confirm, OKey::Enter), None);
    assert_eq!(
        AppViewState::stops(&confirm),
        [Stop::Accept("c".into())],
        "it is a stop of the view, but not a reachable one"
    );
}

#[test]
fn a_collapsed_branch_keeps_its_selected_children_and_reports_them() {
    let view = gallery();
    let mut h = Harness::new(1.0);
    let mut st = AppViewState::default();
    let selected = h.tokens.roles.selected;
    paint(&mut h, &view, &mut st, wide());
    let base = h.quads_of(selected);
    st.key(&view, OKey::Down);
    assert_eq!(
        st.key(&view, OKey::Space),
        Some(AppEvent::Select {
            widget: "navigation".into(),
            items: vec!["berlin".into()]
        })
    );
    st.key(&view, OKey::Top);
    assert_eq!(
        st.key(&view, OKey::Left),
        Some(AppEvent::Expand {
            widget: "navigation".into(),
            node: "group".into(),
            expanded: false
        })
    );
    paint(&mut h, &view, &mut st, wide());
    assert_eq!(h.quads_of(selected), base, "Berlin is hidden, not shown");
    // Selecting the collapsed parent reports Berlin too: it is still selected.
    assert_eq!(
        st.key(&view, OKey::Space),
        Some(AppEvent::Select {
            widget: "navigation".into(),
            items: vec!["group".into(), "berlin".into()]
        })
    );
    paint(&mut h, &view, &mut st, wide());
    assert_eq!(h.quads_of(selected), base + 1, "only the parent is visible");
    // Expanding shows the selection the plugin was told about.
    assert_eq!(
        st.key(&view, OKey::Right),
        Some(AppEvent::Expand {
            widget: "navigation".into(),
            node: "group".into(),
            expanded: true
        })
    );
    paint(&mut h, &view, &mut st, wide());
    assert_eq!(h.quads_of(selected), base + 2, "parent and Berlin");
    assert_eq!(st.selected("navigation"), ["berlin", "group"]);
    // A row that no longer exists is not kept.
    let smaller = view_of(
        r#"{"revision": 2, "root": {"kind": "tree", "id": "navigation", "title": "L", "multiple": true, "items": [
          {"id": "group", "label": "Group", "expanded": true}]}}"#,
    );
    paint(&mut h, &smaller, &mut st, wide());
    assert_eq!(st.selected("navigation"), ["group"]);
}

#[test]
fn backspace_removes_a_whole_emoji_sequence() {
    let view = gallery();
    let mut st = AppViewState::default();
    st.key(&view, OKey::Tab);
    st.key(&view, OKey::Tab);
    assert_eq!(
        st.focus(),
        Some(&Stop::Field("editor".into(), "name".into()))
    );
    assert_eq!(
        st.key(&view, OKey::Edit(Edit::Backspace)),
        Some(AppEvent::Edit {
            widget: "editor".into(),
            field: "name".into(),
            value: "Caf\u{e9} ".into()
        }),
        "the woman-technologist sequence goes in one press"
    );
    assert_eq!(
        cluster_start("a\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"),
        1
    );
    assert_eq!(cluster_start("e\u{301}"), 0);
    assert_eq!(cluster_start("ab"), 1);
    assert_eq!(cluster_start(""), 0);
}

#[test]
fn an_integer_field_takes_a_minus_sign_only_first() {
    let view = AppView::from_json(ODD).expect("JSON");
    let at_field = || AppViewState {
        focus: Some(Stop::Field("f".into(), "n".into())),
        ..AppViewState::default()
    };
    let edit = |value: &str| {
        Some(AppEvent::Edit {
            widget: "f".into(),
            field: "n".into(),
            value: value.into(),
        })
    };
    let mut st = at_field();
    assert_eq!(
        st.key(&view, OKey::Edit(Edit::Insert("--1".into()))),
        edit("-1")
    );
    let mut st = at_field();
    assert_eq!(
        st.key(&view, OKey::Edit(Edit::Insert("1-2".into()))),
        edit("12")
    );
    assert_eq!(
        st.key(&view, OKey::Edit(Edit::Insert("-".into()))),
        None,
        "a sign after digits is refused"
    );
}
