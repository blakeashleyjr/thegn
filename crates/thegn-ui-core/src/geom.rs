//! Cell geometry shared by every frontend.

/// A rectangle in surface cells (origin + size).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub cols: usize,
    pub rows: usize,
}

impl Rect {
    /// Whether cell `(x, y)` falls inside this rect.
    pub fn contains(&self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.cols && y >= self.y && y < self.y + self.rows
    }

    /// The whole screen as a rect (origin 0,0).
    pub fn full(cols: usize, rows: usize) -> Rect {
        Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_is_origin_anchored() {
        assert_eq!(
            Rect::full(80, 24),
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24
            }
        );
    }

    #[test]
    fn contains_is_half_open() {
        let r = Rect {
            x: 2,
            y: 3,
            cols: 4,
            rows: 2,
        };
        assert!(r.contains(2, 3));
        assert!(r.contains(5, 4));
        assert!(!r.contains(6, 4));
        assert!(!r.contains(5, 5));
        assert!(!r.contains(1, 3));
        assert!(!r.contains(2, 2));
        assert!(!Rect::full(0, 0).contains(0, 0));
    }
}
