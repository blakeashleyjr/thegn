//! A minimal widget layer over the retained display-list model.
//!
//! No virtual DOM and no per-frame tree diff: a zone is memoised on a hash of
//! its inputs and, when it does change, repainted whole into a scratch list
//! that is committed only if its instances differ.
//!
//! | module | what |
//! |---|---|
//! | [`tokens`] | the only home of spacing, size, radius, opacity, duration and colour numbers; semantic colour roles |
//! | [`id`] | `ElementId`: stable identity from zone + key |
//! | [`painter`] | draws into a display list **and** registers hit regions in the same pass |
//! | [`hit_map`] | the registered regions; `hit_test` is a lookup |
//! | [`zone`] | `Zone` trait, memoisation, the `Engine` that runs zones |
//! | [`list`] | `VirtualList`: only the rows near the viewport |
//! | [`layer`] | overlay stack: modal / menu / toast / tooltip, focus scopes |
//! | [`text_input`] | single-line input: caret, selection, clipboard hooks, IME preedit |
//! | [`widgets`] | buttons, chips, toggles, tabs, tree rows, section headers, split handles, scrollbars |
//! | [`text_cache`] | shaped UI text, keyed by everything that changes shaping |
//! | [`anim`] | pure tweens (every one ends; none when idle) |

pub mod anim;
pub mod hash;
pub mod hit_map;
pub mod id;
pub mod layer;
pub mod list;
pub mod painter;
pub mod text_cache;
pub mod text_input;
pub mod tokens;
pub mod widgets;
pub mod zone;

#[cfg(test)]
pub(crate) mod alloc_probe;
#[cfg(test)]
mod lint;
#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;
