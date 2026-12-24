//! Settings › Panel's drag-and-drop editor: where everything on the panel sits, and what a drop does.
//!
//! The editor is a real-size drawing of the panel (left) with a shelf of what's hidden (right). While something is
//! dragged, every place it could go is laid out and the one whose spot is nearest the pointer wins, so the answer
//! depends only on where the pointer is and never flips back and forth. No UI in here: the panel draws the result.

use crate::config::{self, MAX_NUMBERS, PanelItem, Settings};

/// The drawing's width, and the parts of it (px; the panel's own sizes, see `Metrics` in app.slint).
pub const WIDTH: f32 = 492.0;
pub const PANEL_W: f32 = 336.0;
pub const SHELF_X: f32 = 352.0;
const PAD: f32 = 12.0; // around the card and the buttons
const CARD_PAD: f32 = 12.0;
const CARD_TOP: f32 = 10.0;
const GAP: f32 = 9.0; // between the big bar, the small bars and the numbers
const MAIN_H: f32 = 44.0;
const TILE_H: f32 = 50.0;
const TILE_GAP: f32 = 8.0;
pub const ACTIONS_H: f32 = 40.0; // Unload / Stop: always there, not movable
const BUTTON_H: f32 = 38.0;
const HEAD_H: f32 = 24.0; // the shelf's headings
const CHIP_H: f32 = 30.0;
const CHIP_GAP: f32 = 6.0;
const MAX_BUTTONS: usize = 2;

/// A bottom button's key in the editor: "btn:web". The rest are readings.
pub const BTN: &str = "btn:";

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Arrangement {
    pub bars: Vec<String>,
    pub nums: Vec<String>,
    pub btns: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Bars,
    Nums,
    Buttons,
    Shelf,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// How the bars are drawn: a big one first, and the small ones stacked, in a row, or as rings.
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub main: bool,
    pub small: String,
}

impl Style {
    pub fn of(s: &Settings) -> Self {
        Style { main: s.bar_style == "main", small: s.small_style.clone() }
    }
    fn bar_cap(&self) -> usize {
        config::MAX_SMALL_BARS + self.main as usize
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub key: String,
    pub zone: Zone,
    /// the big bar
    pub main: bool,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Layout {
    pub placed: Vec<Placed>,
    /// the readings' card (its top is at PAD), the fixed buttons under it, the whole panel, the whole drawing
    pub card_h: f32,
    pub actions_y: f32,
    pub panel_h: f32,
    pub height: f32,
    /// the shelf's second heading (hidden buttons)
    pub shelf_btn_y: f32,
}

impl Layout {
    pub fn rect(&self, key: &str) -> Option<Rect> {
        self.placed.iter().find(|p| p.key == key).map(|p| p.rect)
    }
}

impl Arrangement {
    pub fn of(s: &Settings) -> Self {
        let keys = |bar: bool| s.items.iter().filter(|i| i.bar == bar && s.shows(&i.key)).map(|i| i.key.clone()).collect();
        Arrangement { bars: keys(true), nums: keys(false), btns: s.buttons.iter().map(|b| format!("{BTN}{b}")).collect() }
    }

    /// Write it into the settings. Readings keep their own option; ones whose module is off stay as they were.
    pub fn save_to(&self, s: &mut Settings) {
        let old = std::mem::take(&mut s.items);
        let item = |key: &String, bar: bool| {
            let mut i = old.iter().find(|i| &i.key == key).cloned().unwrap_or_else(|| PanelItem::new(key, bar));
            i.bar = bar;
            i
        };
        let mut items: Vec<PanelItem> = self.bars.iter().map(|k| item(k, true)).chain(self.nums.iter().map(|k| item(k, false))).collect();
        items.extend(old.iter().filter(|i| !s.shows(&i.key)).cloned());
        s.items = items;
        s.buttons = self.btns.iter().map(|b| b.trim_start_matches(BTN).to_string()).collect();
    }

    fn list(&self, z: Zone) -> &[String] {
        match z {
            Zone::Bars => &self.bars,
            Zone::Nums => &self.nums,
            Zone::Buttons => &self.btns,
            Zone::Shelf => &[],
        }
    }

    fn list_mut(&mut self, z: Zone) -> Option<&mut Vec<String>> {
        match z {
            Zone::Bars => Some(&mut self.bars),
            Zone::Nums => Some(&mut self.nums),
            Zone::Buttons => Some(&mut self.btns),
            Zone::Shelf => None,
        }
    }

    /// Where `key` is now (the shelf when it's not on the panel).
    pub fn find(&self, key: &str) -> (Zone, usize) {
        for z in [Zone::Bars, Zone::Nums, Zone::Buttons] {
            if let Some(i) = self.list(z).iter().position(|k| k == key) {
                return (z, i);
            }
        }
        (Zone::Shelf, 0)
    }

    /// Move `key` to place `at` of `zone`. In a full zone it swaps with the one there, which goes where `key` came
    /// from if it can (a number-only reading can't become a bar: it goes to the shelf).
    pub fn moved(&self, key: &str, zone: Zone, at: usize, style: &Style) -> Arrangement {
        let (from, from_at) = self.find(key);
        let mut a = self.clone();
        if let Some(l) = a.list_mut(from) {
            l.remove(from_at);
        }
        let cap = cap(zone, style);
        let Some(l) = a.list_mut(zone) else { return a };
        if l.len() < cap {
            l.insert(at.min(l.len()), key.to_string());
            return a;
        }
        let at = at.min(cap.saturating_sub(1));
        let bumped = std::mem::replace(&mut l[at], key.to_string());
        if allowed(&bumped, from) {
            if let Some(l) = a.list_mut(from) {
                l.insert(from_at.min(l.len()), bumped);
            }
        }
        a
    }
}

fn cap(z: Zone, style: &Style) -> usize {
    match z {
        Zone::Bars => style.bar_cap(),
        Zone::Nums => MAX_NUMBERS,
        Zone::Buttons => MAX_BUTTONS,
        Zone::Shelf => usize::MAX,
    }
}

/// May `key` go to `zone`? Buttons only among the buttons, bars only for readings that have a size.
pub fn allowed(key: &str, zone: Zone) -> bool {
    match (key.starts_with(BTN), zone) {
        (_, Zone::Shelf) => true,
        (true, z) => z == Zone::Buttons,
        (false, Zone::Nums) => true,
        (false, Zone::Bars) => config::kind(key).is_some_and(|k| k.can_bar),
        (false, Zone::Buttons) => false,
    }
}

/// Everything's place. `all` is every reading and button there is, in the shelf's order.
pub fn layout(a: &Arrangement, all: &[String], style: &Style) -> Layout {
    let mut l = Layout::default();
    let (x, w) = (PAD + CARD_PAD, PANEL_W - 2.0 * (PAD + CARD_PAD));
    let mut y = PAD + CARD_TOP;
    let mut any = false;
    let mut put = |key: &String, zone, main, x, y, w, h| l.placed.push(Placed { key: key.clone(), zone, main, rect: Rect { x, y, w, h } });

    let small = if style.main { a.bars.get(1..).unwrap_or(&[]) } else { &a.bars[..] };
    if let (true, Some(b)) = (style.main, a.bars.first()) {
        put(b, Zone::Bars, true, x, y, w, MAIN_H);
        y += MAIN_H;
        any = true;
    }
    if !small.is_empty() {
        if any {
            y += GAP;
        }
        let n = small.len() as f32;
        if style.small == "stack" {
            let (h, gap) = if style.main { (17.0, 6.0) } else { (20.0, 8.0) };
            for (i, b) in small.iter().enumerate() {
                put(b, Zone::Bars, false, x, y + i as f32 * (h + gap), w, h);
            }
            y += n * h + (n - 1.0) * gap;
        } else {
            let h = if style.small == "pie" { 34.0 } else { 36.0 };
            let cw = (w - (n - 1.0) * 12.0) / n;
            for (i, b) in small.iter().enumerate() {
                put(b, Zone::Bars, false, x + i as f32 * (cw + 12.0), y, cw, h);
            }
            y += h;
        }
        any = true;
    }
    // the panel's own rule: 1-3 in a row, 4 as 2 × 2, 5 as 3 + 2, 6 as 3 + 3
    let n = a.nums.len();
    if n > 0 {
        if any {
            y += GAP + 2.0;
        }
        let cols = if n == 4 { 2 } else { n.min(3) };
        for (i, k) in a.nums.iter().enumerate() {
            let r = i / cols;
            let in_row = cols.min(n - r * cols) as f32;
            let tw = (w - (in_row - 1.0) * TILE_GAP) / in_row;
            put(k, Zone::Nums, false, x + (i - r * cols) as f32 * (tw + TILE_GAP), y + r as f32 * (TILE_H + TILE_GAP), tw, TILE_H);
        }
        let rows = n.div_ceil(cols) as f32;
        y += rows * TILE_H + (rows - 1.0) * TILE_GAP;
        any = true;
    }
    if !any {
        y += TILE_H; // an empty card still has room to drop on
    }
    y += CARD_PAD;
    let card_h = y - PAD;
    y += PAD;
    let actions_y = y;
    y += ACTIONS_H;
    if !a.btns.is_empty() {
        y += 8.0;
        let n = a.btns.len() as f32;
        let bw = (PANEL_W - 2.0 * PAD - (n - 1.0) * 8.0) / n;
        for (i, b) in a.btns.iter().enumerate() {
            put(b, Zone::Buttons, false, PAD + i as f32 * (bw + 8.0), y, bw, BUTTON_H);
        }
        y += BUTTON_H;
    }
    let panel_h = y + PAD;

    // the shelf: hidden readings, then hidden buttons
    let on = |k: &String| a.bars.contains(k) || a.nums.contains(k) || a.btns.contains(k);
    let mut sy = 10.0 + HEAD_H;
    let chip_w = WIDTH - SHELF_X - 20.0;
    let mut chips = |btn: bool, sy: &mut f32| {
        let mut none = true;
        for k in all.iter().filter(|k| k.starts_with(BTN) == btn && !on(k)) {
            put(k, Zone::Shelf, false, SHELF_X + 10.0, *sy, chip_w, CHIP_H);
            *sy += CHIP_H + CHIP_GAP;
            none = false;
        }
        if none {
            *sy += CHIP_H + CHIP_GAP;
        }
    };
    chips(false, &mut sy);
    sy += 6.0;
    let shelf_btn_y = sy;
    sy += HEAD_H;
    chips(true, &mut sy);
    l.card_h = card_h;
    l.actions_y = actions_y;
    l.panel_h = panel_h;
    l.shelf_btn_y = shelf_btn_y;
    l.height = panel_h.max(sy + 4.0);
    l
}

/// How far a point is from a place: 0 inside, plus a little for being off its middle (so of two places that both
/// hold the point, the better centred one wins).
fn score(r: Rect, px: f32, py: f32) -> f32 {
    let dx = (r.x - px).max(px - (r.x + r.w)).max(0.0);
    let dy = (r.y - py).max(py - (r.y + r.h)).max(0.0);
    let off = ((px - (r.x + r.w / 2.0)) / r.w.max(1.0)).abs() + ((py - (r.y + r.h / 2.0)) / r.h.max(1.0)).abs();
    (dx * dx + dy * dy).sqrt() + off
}

/// Where `key`, dragged from its place in `start`, goes with the pointer at (px, py).
pub fn target(start: &Arrangement, key: &str, px: f32, py: f32, all: &[String], style: &Style) -> (Zone, usize) {
    if px >= SHELF_X - 8.0 {
        return (Zone::Shelf, 0);
    }
    let (from, _) = start.find(key);
    let mut best = (f32::MAX, (Zone::Shelf, 0));
    for z in [Zone::Bars, Zone::Nums, Zone::Buttons] {
        if !allowed(key, z) {
            continue;
        }
        let others = start.list(z).len() - (from == z) as usize;
        for at in 0..=others.min(cap(z, style) - 1) {
            let Some(r) = layout(&start.moved(key, z, at, style), all, style).rect(key) else { continue };
            let sc = score(r, px, py);
            if sc < best.0 {
                best = (sc, (z, at));
            }
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(k: &[&str]) -> Vec<String> {
        k.iter().map(|s| s.to_string()).collect()
    }
    fn all() -> Vec<String> {
        config::ITEMS.iter().map(|k| k.key.to_string()).chain(["web", "restart", "chat", "logs"].map(|b| format!("{BTN}{b}"))).collect()
    }
    fn style(small: &str) -> Style {
        Style { main: true, small: small.into() }
    }
    fn usual() -> Arrangement {
        Arrangement {
            bars: v(&["vram", "ram", "context"]),
            nums: v(&["speed", "requests", "temp", "cache", "last", "uptime"]),
            btns: v(&["btn:web", "btn:restart"]),
        }
    }
    fn drop_at(a: &Arrangement, key: &str, onto: &str, st: &Style) -> Arrangement {
        let r = layout(a, &all(), st).rect(onto).unwrap();
        let (z, i) = target(a, key, r.x + r.w / 2.0, r.y + r.h / 2.0, &all(), st);
        a.moved(key, z, i, st)
    }

    #[test]
    fn dropping_on_a_tile_takes_its_place() {
        let a = drop_at(&usual(), "speed", "temp", &style("row"));
        assert_eq!(a.nums, v(&["requests", "temp", "speed", "cache", "last", "uptime"]));
        let a = drop_at(&usual(), "uptime", "speed", &style("row"));
        assert_eq!(a.nums, v(&["uptime", "speed", "requests", "temp", "cache", "last"]));
        assert_eq!(drop_at(&usual(), "cache", "cache", &style("row")), usual(), "back on its own place: nothing changes");
    }

    #[test]
    fn any_bar_can_be_the_big_one() {
        for small in ["stack", "row", "pie"] {
            assert_eq!(drop_at(&usual(), "context", "vram", &style(small)).bars, v(&["context", "vram", "ram"]), "{small}");
        }
    }

    #[test]
    fn bars_and_numbers_switch_by_where_they_land() {
        // a bar into the full numbers: it swaps with the one there, if that one can be a bar
        let a = drop_at(&usual(), "ram", "cache", &style("row"));
        assert_eq!((a.bars.clone(), a.nums.clone()), (v(&["vram", "cache", "context"]), v(&["speed", "requests", "temp", "ram", "last", "uptime"])));
        // the one there can't be a bar: it goes to the shelf
        let a = drop_at(&usual(), "ram", "temp", &style("row"));
        assert_eq!(a.bars, v(&["vram", "context"]));
        assert!(a.nums.contains(&"ram".to_string()) && a.find("temp").0 == Zone::Shelf);
        // a number-only reading held over the bars goes to the nearest number place instead
        let r = layout(&usual(), &all(), &style("row")).rect("vram").unwrap();
        assert_eq!(target(&usual(), "speed", r.x + 20.0, r.y + 5.0, &all(), &style("row")), (Zone::Nums, 0));
    }

    #[test]
    fn the_shelf_hides_and_gives_back() {
        let st = style("row");
        assert_eq!(target(&usual(), "speed", SHELF_X + 30.0, 80.0, &all(), &st).0, Zone::Shelf);
        let a = usual().moved("speed", Zone::Shelf, 0, &st);
        assert!(!a.nums.contains(&"speed".to_string()) && a.nums.len() == 5);
        // from the shelf onto a tile, with room
        let b = drop_at(&a, "gpu", "temp", &st);
        assert_eq!(b.nums.len(), 6);
        assert!(b.nums.contains(&"gpu".to_string()) && b.nums.contains(&"temp".to_string()));
        // with no room it replaces the one it's dropped on
        let c = drop_at(&usual(), "gpu", "temp", &st);
        assert_eq!(c.nums, v(&["speed", "requests", "gpu", "cache", "last", "uptime"]));
    }

    #[test]
    fn buttons_stay_with_the_buttons() {
        let st = style("row");
        assert_eq!(drop_at(&usual(), "btn:restart", "btn:web", &st).btns, v(&["btn:restart", "btn:web"]));
        assert_eq!(drop_at(&usual(), "btn:chat", "btn:web", &st).btns, v(&["btn:chat", "btn:restart"]), "full: it replaces");
        let r = layout(&usual(), &all(), &st).rect("temp").unwrap();
        assert_eq!(target(&usual(), "btn:web", r.x, r.y, &all(), &st).0, Zone::Buttons, "never among the readings");
    }

    #[test]
    fn nothing_overlaps_or_leaves_the_drawing_and_caps_hold_wherever_it_is_dropped() {
        let empty = Arrangement::default();
        for start in [usual(), empty, Arrangement { bars: v(&["vram", "ram", "context", "gpu"]), nums: v(&["speed"]), btns: v(&["btn:logs"]) }] {
            for small in ["stack", "row", "pie"] {
                for main in [true, false] {
                    let st = Style { main, small: small.into() };
                    if start.bars.len() > st.bar_cap() {
                        continue;
                    }
                    for key in all() {
                        for px in (-20..520).step_by(45) {
                            for py in (-20..420).step_by(35) {
                                let (z, at) = target(&start, &key, px as f32, py as f32, &all(), &st);
                                let a = start.moved(&key, z, at, &st);
                                assert!(a.bars.len() <= st.bar_cap() && a.nums.len() <= MAX_NUMBERS && a.btns.len() <= MAX_BUTTONS);
                                assert!(a.bars.iter().all(|k| allowed(k, Zone::Bars)));
                                let l = layout(&a, &all(), &st);
                                assert_eq!(l.placed.len(), all().len(), "everything is somewhere, once");
                                for (i, p) in l.placed.iter().enumerate() {
                                    let r = p.rect;
                                    assert!(r.x >= 0.0 && r.x + r.w <= WIDTH + 0.1 && r.y + r.h <= l.height + 0.1, "{} {:?}", p.key, r);
                                    for q in &l.placed[i + 1..] {
                                        let s = q.rect;
                                        let apart = r.x + r.w <= s.x + 0.1 || s.x + s.w <= r.x + 0.1 || r.y + r.h <= s.y + 0.1 || s.y + s.h <= r.y + 0.1;
                                        assert!(apart, "{} over {}", p.key, q.key);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn settings_round_trip_keeps_each_readings_option() {
        let mut s = Settings::default();
        s.items.iter_mut().find(|i| i.key == "speed").unwrap().sub = false;
        let a = Arrangement::of(&s).moved("speed", Zone::Nums, 3, &Style::of(&s));
        a.save_to(&mut s);
        assert_eq!(Arrangement::of(&s), a);
        assert!(!s.items.iter().find(|i| i.key == "speed").unwrap().sub);
    }
}
