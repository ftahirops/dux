//! Breakpoints and the shapes every screen is cut into (spec UI-5, UI-8).
//!
//! Wide (140 columns or more): a list with its detail panel on the right.
//! Medium (100 to 139): the detail panel under the list. Narrow (under
//! 100): one column, fewer table columns, shorter labels. Below 60x15 the
//! UI only says how big the terminal must be.

use ratatui::layout::{Constraint, Layout, Rect};

pub const MIN_W: u16 = 60;
pub const MIN_H: u16 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Class {
    Narrow,
    #[default]
    Medium,
    Wide,
}

pub fn class(width: u16) -> Class {
    if width >= 140 {
        Class::Wide
    } else if width >= 100 {
        Class::Medium
    } else {
        Class::Narrow
    }
}

pub fn too_small(area: Rect) -> bool {
    area.width < MIN_W || area.height < MIN_H
}

/// A list and its detail panel: right of the list when wide, under it
/// otherwise; no detail when there is no room for both.
pub fn split_detail(area: Rect, cls: Class, detail_h: u16, detail_w: u16) -> (Rect, Option<Rect>) {
    if cls == Class::Wide && area.width >= 100 {
        let w = detail_w.min(area.width * 2 / 5);
        let p = Layout::horizontal([Constraint::Min(40), Constraint::Length(w)]).split(area);
        return (p[0], Some(p[1]));
    }
    let h = if cls == Class::Narrow {
        detail_h.min(7)
    } else {
        detail_h
    };
    if area.height >= h + 7 {
        let p = Layout::vertical([Constraint::Min(5), Constraint::Length(h)]).split(area);
        (p[0], Some(p[1]))
    } else {
        (area, None)
    }
}

/// A rectangle of `w` x `h` centred in `area` (clipped to it).
pub fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breakpoints_and_splits() {
        assert_eq!(class(60), Class::Narrow);
        assert_eq!(class(99), Class::Narrow);
        assert_eq!(class(100), Class::Medium);
        assert_eq!(class(139), Class::Medium);
        assert_eq!(class(140), Class::Wide);
        assert!(too_small(Rect::new(0, 0, 59, 40)));
        assert!(too_small(Rect::new(0, 0, 200, 14)));
        assert!(!too_small(Rect::new(0, 0, 60, 15)));
        let a = Rect::new(0, 0, 200, 40);
        let (l, d) = split_detail(a, Class::Wide, 8, 60);
        assert_eq!(d.unwrap().width, 60);
        assert_eq!(l.width, 140);
        let (l, d) = split_detail(Rect::new(0, 0, 120, 30), Class::Medium, 8, 60);
        assert_eq!((l.height, d.unwrap().height), (22, 8));
        let (l, d) = split_detail(Rect::new(0, 0, 80, 10), Class::Narrow, 8, 60);
        assert!(d.is_none());
        assert_eq!(l.height, 10);
        let c = centered(Rect::new(0, 0, 10, 4), 20, 2);
        assert_eq!(c, Rect::new(0, 1, 10, 2));
    }
}
