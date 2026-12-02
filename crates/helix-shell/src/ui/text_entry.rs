//! The shell's one-line text fields (helixdesktop/spec
//! `contracts/wayland/README.md`, "Shell text fields and the
//! clipboard"): the editing keys, and drawing a field's text with its
//! caret and selection. The editing itself is
//! [`crate::text_edit::TextEdit`].

use super::{caret, label, Canvas, Keysym, Modifiers, Rect, Text, FG};
use crate::text_edit::TextEdit;

/// Do what an editing key does to `edit`, as in a GTK entry: Left and
/// Right (by a word with Ctrl), Home and End, each with Shift to select;
/// Ctrl+A; Backspace and Delete (by a word with Ctrl); typing. False if
/// it is not an editing key (Up, Return, Escape, other shortcuts), for
/// the field's owner to handle. Copy, cut and paste are
/// `ui/clipboard.rs`'s.
pub(super) fn edit_key(edit: &mut TextEdit, keysym: Keysym, mods: &Modifiers, utf8: Option<&str>) -> bool {
    edit_key_max(edit, keysym, mods, utf8, usize::MAX)
}

/// [`edit_key`] in a field that holds at most `max` characters.
pub(super) fn edit_key_max(edit: &mut TextEdit, keysym: Keysym, mods: &Modifiers, utf8: Option<&str>, max: usize) -> bool {
    let (ctrl, shift) = (mods.ctrl, mods.shift);
    // Left and Right go the way they point: back through a line that
    // reads right to left.
    let rtl = helix_draw::bidi::line_is_rtl(&edit.text);
    let arrow = |forward: bool, edit: &mut TextEdit| {
        let forward = forward != rtl;
        if ctrl {
            edit.step_word(forward, shift);
        } else {
            edit.step(if forward { 1 } else { -1 }, shift);
        }
    };
    match keysym {
        Keysym::Left | Keysym::KP_Left if !mods.alt => arrow(false, edit),
        Keysym::Right | Keysym::KP_Right if !mods.alt => arrow(true, edit),
        Keysym::Home | Keysym::KP_Home if !mods.alt => edit.move_to(0, shift),
        Keysym::End | Keysym::KP_End if !mods.alt => edit.move_to(usize::MAX, shift),
        Keysym::a | Keysym::A if ctrl && !mods.alt => edit.select_all(),
        Keysym::BackSpace if ctrl => edit.backspace_word(),
        Keysym::BackSpace => edit.backspace(),
        Keysym::Delete | Keysym::KP_Delete if ctrl => edit.delete_word(),
        Keysym::Delete | Keysym::KP_Delete => edit.delete(),
        _ if !ctrl && !mods.alt => match utf8.filter(|t| t.chars().any(|c| !c.is_control())) {
            Some(t) => edit.insert_max(t, max),
            None => return false,
        },
        _ => return false,
    }
    true
}

/// A field's text laid out on its line, in layout coordinates (before a
/// mirrored canvas flips them) from the start of the drawn run.
struct Line {
    /// Each character's box (logical order): its left edge, its advance,
    /// and whether reading on goes leftwards from it.
    boxes: Vec<(f32, f32, bool)>,
}

impl Line {
    fn new(text: Option<&Text>, s: &str, px: f32, mirrored: bool) -> Self {
        let Some(t) = text else { return Self { boxes: Vec::new() } };
        let places = helix_draw::bidi::visual_places(s);
        let visual = helix_draw::bidi::visual(s);
        let mut advances = t.advances(&visual, px);
        if advances.len() != places.len() {
            // (A layout that does not give one advance per character.)
            advances = visual.chars().map(|c| t.width(c.encode_utf8(&mut [0; 4]), px)).collect();
        }
        let mut lefts = Vec::with_capacity(advances.len());
        let mut x = 0.0;
        for a in &advances {
            lefts.push(x);
            x += a;
        }
        let width = x;
        let boxes = places
            .iter()
            .map(|&(v, rtl)| {
                let (l, a) = (lefts[v], advances[v]);
                // On a mirrored canvas the run lands mirrored but its
                // glyphs read as drawn.
                if mirrored { (width - l - a, a, !rtl) } else { (l, a, rtl) }
            })
            .collect();
        Self { boxes }
    }

    /// Where the caret before character `i` goes: after the character
    /// before it, else before the first.
    fn caret_x(&self, i: usize) -> f32 {
        match (i.checked_sub(1).and_then(|p| self.boxes.get(p)), self.boxes.first()) {
            (Some(&(l, a, back)), _) => if back { l } else { l + a },
            (None, Some(&(l, a, back))) => if back { l + a } else { l },
            (None, None) => 0.0,
        }
    }

    /// Characters `a..b`'s boxes, joined where they touch.
    fn spans(&self, a: usize, b: usize) -> Vec<(f32, f32)> {
        let mut parts: Vec<(f32, f32)> = self.boxes.iter().skip(a).take(b.saturating_sub(a)).map(|&(l, w, _)| (l, l + w)).collect();
        parts.sort_by(|x, y| x.0.total_cmp(&y.0));
        let mut out: Vec<(f32, f32)> = Vec::new();
        for (l, r) in parts {
            match out.last_mut() {
                Some(last) if l <= last.1 + 0.5 => last.1 = last.1.max(r),
                _ => out.push((l, r)),
            }
        }
        out
    }
}

/// How far a field's text is scrolled back to keep the caret within
/// `room`.
fn scroll(line: &Line, caret_at: usize, room: f32) -> f32 {
    (line.caret_x(caret_at) - room).max(0.0)
}

/// How far `edit`'s text is scrolled in a field `room` wide (as
/// [`paint`] draws it), for its characters' places on the accessibility
/// bus.
pub(super) fn scrolled(text: Option<&Text>, edit: &TextEdit, px: f32, room: f32, mirrored: bool) -> f32 {
    scroll(&Line::new(text, &edit.text, px, mirrored), edit.caret, room)
}

/// Field node `node` with `edit`'s caret and selection, and where its
/// characters are painted (as [`paint`] draws them from `x`, at most
/// `room` wide, in a field from `y`, `h` tall), for the accessibility bus.
pub(super) fn a11y(node: crate::a11y::Node, text: Option<&Text>, edit: &TextEdit, px: f32, (x, room): (f32, f32), (y, h): (i32, i32)) -> crate::a11y::Node {
    let advances = text.map(|t| t.advances(&edit.text, px)).unwrap_or_default();
    let x = x - scrolled(text, edit, px, room, helix_draw::rtl());
    node.chars(crate::a11y::Chars { x, y, h, advances }).caret(edit.anchor.unwrap_or(edit.caret), edit.caret)
}

/// Draw `edit`'s text from `x` on baseline `base` in field `r`, at most
/// `room` wide (scrolled to keep the caret in view), with its selection
/// and (while `focused`) its caret.
pub(super) fn paint(canvas: &mut Canvas, text: Option<&Text>, r: Rect, edit: &TextEdit, (x, base, room): (f32, f32, f32), px: f32, focused: bool) {
    let line = Line::new(text, &edit.text, px, canvas.is_mirrored());
    let x0 = x - scroll(&line, edit.caret, room);
    let clip = canvas.push_clip(x as i32 - 2, r.y, room as i32 + 4, r.h);
    if let Some((a, b)) = edit.selection().filter(|_| focused) {
        let hh = (px * helix_draw::theme::text_scale() * 1.5).round();
        let y = f64::from(r.y) + (f64::from(r.h) - f64::from(hh)) / 2.0;
        for (l, rr) in line.spans(a, b) {
            canvas.round_rect(f64::from(x0 + l), y, f64::from(rr - l), f64::from(hh), 2.0, (super::accent() & 0x00FF_FFFF) | 0x8000_0000);
        }
    }
    label(text, canvas, &edit.text, x0, base, px, FG, f32::MAX);
    if focused {
        caret(canvas, r, (x0 + line.caret_x(edit.caret)).round() as i32 - 1, px);
    }
    canvas.restore_clip(clip);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::{App, Launcher};

    fn mods(ctrl: bool, shift: bool) -> Modifiers {
        Modifiers { ctrl, shift, ..Default::default() }
    }

    fn app(id: &str, name: &str) -> App {
        App { id: format!("{id}.desktop"), name: name.into(), search: String::new(), categories: Vec::new() }
    }

    /// A key in the launcher's search field.
    fn key(l: &mut Launcher, keysym: Keysym, ctrl: bool, shift: bool, typed: Option<&str>) -> bool {
        let mut used = false;
        l.edit(|q| used = edit_key(q, keysym, &mods(ctrl, shift), typed));
        used
    }

    fn names(l: &Launcher) -> Vec<String> {
        l.results.iter().map(|h| l.row_label(*h).0.to_owned()).collect()
    }

    #[test]
    fn launcher_search_keys() {
        let mut l = Launcher::new(vec![app("org.gnome.Calculator", "Calculator"), app("firefox", "Firefox"), app("org.gnome.Files", "Files"), app("org.gnome.Maps", "Maps")]);
        let typing = |l: &mut Launcher, s: &str| assert!(key(l, Keysym::NoSymbol, false, false, Some(s)));
        typing(&mut l, "ap");
        assert_eq!(names(&l), ["Maps"]);
        // Home, then typing at the start: the results follow.
        assert!(key(&mut l, Keysym::Home, false, false, None));
        assert_eq!(l.query.caret, 0);
        typing(&mut l, "M");
        assert_eq!((l.query.text.as_str(), names(&l)), ("Map", vec!["Maps".to_owned()]));
        // End, and Delete at the end does nothing.
        assert!(key(&mut l, Keysym::End, false, false, None));
        assert_eq!(l.query.caret, 3);
        assert!(!l.edit(|q| q.delete()), "nothing after the caret");
        // Shift selects; typing replaces the selection.
        key(&mut l, Keysym::Left, false, true, None);
        key(&mut l, Keysym::Left, false, true, None);
        assert_eq!(l.query.selected_text(), "ap");
        typing(&mut l, "ile");
        assert_eq!((l.query.text.as_str(), names(&l)), ("Mile", Vec::<String>::new()));
        // Delete after Home takes the first character.
        key(&mut l, Keysym::Home, false, false, None);
        key(&mut l, Keysym::Delete, false, false, None);
        assert_eq!((l.query.text.as_str(), names(&l)), ("ile", vec!["Files".to_owned()]));
        // Word steps and Ctrl+Backspace.
        l.set_query("gnome fi");
        key(&mut l, Keysym::Left, true, false, None);
        assert_eq!(l.query.caret, 6, "back to the start of \"fi\"");
        key(&mut l, Keysym::Right, true, true, None);
        assert_eq!(l.query.selected_text(), "fi");
        key(&mut l, Keysym::End, false, false, None);
        key(&mut l, Keysym::BackSpace, true, false, None);
        assert_eq!(l.query.text, "gnome ");
        assert_eq!(names(&l).len(), 3, "the GNOME apps again");
        // Ctrl+A, then typing over everything.
        key(&mut l, Keysym::a, true, false, Some("a"));
        typing(&mut l, "fire");
        assert_eq!((l.query.text.as_str(), names(&l)), ("fire", vec!["Firefox".to_owned()]));
        // Keys that are not the field's.
        for k in [Keysym::Up, Keysym::Down, Keysym::Return, Keysym::Escape, Keysym::Page_Down] {
            let typed = (k == Keysym::Return).then_some("\r");
            assert!(!key(&mut l, k, false, false, typed), "{k:?}");
        }
        assert!(!key(&mut l, Keysym::d, true, false, Some("d")), "Ctrl+D is the launcher's");
        // A paste is one line: its line breaks become spaces.
        l.edit(|q| {
            q.select_all();
            q.insert(&super::super::clipboard::one_line("fire\nfox\n"));
        });
        assert_eq!(l.query.text, "fire fox");
    }

    #[test]
    fn right_to_left_keys() {
        // Left goes on through Hebrew.
        let mut e = TextEdit::new("אבג");
        e.move_to(0, false);
        edit_key(&mut e, Keysym::Left, &mods(false, false), None);
        assert_eq!(e.caret, 1);
        edit_key(&mut e, Keysym::Right, &mods(false, false), None);
        assert_eq!(e.caret, 0);
    }

    #[test]
    fn caret_places() {
        // Without fonts nothing is placed.
        let l = Line::new(None, "abc", 17.0, false);
        assert_eq!(l.caret_x(2), 0.0);
        // Boxes by hand: "ab" left to right, 10 each.
        let ltr = Line { boxes: vec![(0.0, 10.0, false), (10.0, 10.0, false)] };
        assert_eq!((ltr.caret_x(0), ltr.caret_x(1), ltr.caret_x(2)), (0.0, 10.0, 20.0));
        // Two Hebrew letters: the first drawn on the right.
        let rtl = Line { boxes: vec![(10.0, 10.0, true), (0.0, 10.0, true)] };
        assert_eq!((rtl.caret_x(0), rtl.caret_x(1), rtl.caret_x(2)), (20.0, 10.0, 0.0));
        assert_eq!(rtl.spans(0, 2), [(0.0, 20.0)], "joined");
        assert_eq!(scroll(&ltr, 2, 15.0), 5.0);
        assert_eq!(scroll(&ltr, 0, 15.0), 0.0);
    }

    #[test]
    fn mirrored_line() {
        let Some(text) = helix_draw::Text::load() else { return };
        // On a mirrored canvas Latin text's caret runs from the run's
        // right end (its start) leftwards in layout coordinates.
        let plain = Line::new(Some(&text), "ab", 17.0, false);
        let mirrored = Line::new(Some(&text), "ab", 17.0, true);
        let w = plain.caret_x(2);
        assert!(w > 0.0);
        assert!((mirrored.caret_x(0) - w).abs() < 0.01 && mirrored.caret_x(2).abs() < 0.01);
    }
}
