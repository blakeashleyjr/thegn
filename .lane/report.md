Verdict: partial

THE-3991 fix pass. Partial because span-slot role mapping (finding 8) is deferred and the resident-plugin transport is out of scope. Nothing was compiled or run (lane rules); the ratchet script could not be executed in this sandbox either.

## Changed
- `gui/thegn-gui/src/view/app_view.rs`: model gains `AppView.state_scope` and `Widget::Form.instance`. `AppViewState` is `Clone` and records the drawn view, painted stops and bounds. `key`/`click` ignore any view that is not the last drawn one (before first draw, logical stops stand in). `adopt` resets on scope change and prunes selections, expansions, cursors and edits for rows/forms that no longer exist; edits are keyed `(form, instance, field)`. Row targets use row ids; every target is clipped to the draw rect; `button` takes an available rect and is bounded; toggle and tree disclosure are bounded; only painted controls are stops, so a confirmation that was not drawn cannot be accepted. `press` revalidates action/confirm/cancel against the view. Select events list every selected row that exists (hidden ones included, tree order). Backspace uses `cluster_start`; integer minus only first. `stamp()` added.
- `view/app_view/gallery.rs` (new): `GalleryState` (fixture view + shared state), `paint`, last-event caption, test-only `first_row_point`.
- Gallery entry point: `Overlay::Gallery` (`surfaces.rs`), `geom::Kind::Gallery`, `UiAction::OpenPluginGallery` (id `gui-plugin-gallery`, palette entry), key routing and press routing in `app/surfaces_app.rs`, painting in `view/surface.rs`, a11y arms in `a11y/from_app.rs`.
- Finding 7: `app.rs` + `surfaces_app.rs::on_plugins_feature` unfollow `plugins`, drop the stored body and refresh chips when `plugins.v1`/`views.v1` is lost; regain follows through the existing paths.
- Finding 8: deferred; `openspec/specs/plugin-runtime/spec.md` now says plain-text-only until the topic carries spans, and adds scenarios for the delivered behaviour and the gallery.

## Tests added
- `view/app_view/tests.rs`: `input_acts_only_on_the_view_that_was_drawn` (disabled/removed), `a_changed_confirmation_is_not_accepted_by_a_click_on_the_old_one`, `a_reordered_list_does_not_aim_a_click_at_another_row`, `edits_stay_with_their_state_scope_and_form_instance` (incl. submitted values), `controls_stay_inside_their_widget_and_a_hidden_confirmation_cannot_be_accepted`, `a_collapsed_branch_keeps_its_selected_children_and_reports_them` (event and painted selection), `backspace_removes_a_whole_emoji_sequence`, `an_integer_field_takes_a_minus_sign_only_first`.
- `app/surfaces_app/tests.rs`: `the_plugin_gallery_answers_the_keyboard_and_the_pointer_through_the_app` (action, key, pointer press via dry hit map, Esc), `losing_plugin_views_clears_the_segments_and_regaining_them_follows_again`; gallery added to the each-surface-opens list.

## Unsure points
- `surfaces_app.rs` surface_press let-chain borrowing `self.surfaces.overlay` mutably then `self.pointer` (disjoint fields, should be fine).
- Gallery pointer test relies on `View::dry_hit_map` painting the overlay and on `ReducedMotion(true)` giving zero motion offset.
- `quads_of(roles.selected)` assumes no other widget fills with that colour (test uses differences).
- Hit-test: gallery body uses `SurfaceHit::Page`; first-frame focus highlight may lag one frame if the first logical stop is not painted.
- Existing tests assumed `AppViewState` before any draw works; kept via the "never drawn" path.
- Not run: ratchet script, any build or test.

## Not done
- Span-slot to role mapping and wire span projection (needs `thegn-proto`/host change, out of scope); suggest a follow-up issue.
- Plugin transport for AppView events (the gallery shows events as text).
- Flag-emoji (regional indicator pair) Backspace is not handled.
