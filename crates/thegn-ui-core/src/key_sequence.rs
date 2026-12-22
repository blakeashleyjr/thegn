//! Frontend-neutral sequence decoding shared by the terminal host and GUI.
//!
//! Frontends own their key and action types. This module owns the common step:
//! append a key, ask the frontend's keymap whether the prefix is complete or
//! still viable, and clear it when no binding matches.

/// How a candidate key prefix resolves in a frontend's keymap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution<T> {
    /// No binding starts with this prefix.
    None,
    /// A longer binding starts with this prefix.
    Pending,
    /// This prefix resolves to an action.
    Matched(T),
}

/// Apply one key to a pending sequence using a frontend's binding lookup.
///
/// The returned vector is the next pending prefix. It is empty after a
/// complete match or when the key does not continue a binding.
pub fn decode<K: Clone, T>(
    pending: &[K],
    key: K,
    mut resolve: impl FnMut(&[K]) -> Resolution<T>,
) -> (Vec<K>, Resolution<T>) {
    let mut candidate = pending.to_vec();
    candidate.push(key);
    match resolve(&candidate) {
        Resolution::Pending => (candidate, Resolution::Pending),
        Resolution::Matched(action) => (Vec::new(), Resolution::Matched(action)),
        Resolution::None => (Vec::new(), Resolution::None),
    }
}

#[cfg(test)]
mod tests {
    use super::{Resolution, decode};

    #[test]
    fn decode_tracks_prefix_match_and_failure() {
        let entries = [(vec!['g', 'g'], 7), (vec!['x'], 9)];
        let lookup = |prefix: &[char]| {
            if let Some((_, action)) = entries.iter().find(|(seq, _)| seq == prefix) {
                Resolution::Matched(*action)
            } else if entries
                .iter()
                .any(|(seq, _)| seq.len() > prefix.len() && seq.starts_with(prefix))
            {
                Resolution::Pending
            } else {
                Resolution::None
            }
        };

        let (pending, result) = decode(&[], 'g', lookup);
        assert_eq!(pending, vec!['g']);
        assert_eq!(result, Resolution::Pending);
        let (pending, result) = decode(&pending, 'g', lookup);
        assert!(pending.is_empty());
        assert_eq!(result, Resolution::Matched(7));
        let (_, result) = decode(&['g'], 'x', lookup);
        assert_eq!(result, Resolution::None);
    }
}
