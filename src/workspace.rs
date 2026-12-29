//! Pure tab/split layout and focus model; IDs never change when panes move.
pub type PaneId = u64;
pub const MAX_TABS: usize = 8;
pub const MAX_PANES: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}
impl Rect {
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.width && y < self.y + self.height
    }
}
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Columns,
    Rows,
}
/// A split's position in the active tab's tree and the area it divides.
#[derive(Clone, Debug, PartialEq)]
pub struct Divider {
    path: Vec<bool>,
    pub axis: Axis,
    rect: Rect,
}
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
enum Node {
    Pane(PaneId),
    Split {
        axis: Axis,
        /// Share of the space (excluding the gap) given to `first`.
        ratio: f32,
        first: Box<Node>,
        second: Box<Node>,
    },
}
fn divide(axis: Axis, ratio: f32, rect: Rect, gap: f32) -> (Rect, Rect) {
    match axis {
        Axis::Columns => {
            let gap = gap.min(rect.width);
            let width = ((rect.width - gap) * ratio).floor();
            (
                Rect { width, ..rect },
                Rect {
                    x: rect.x + width + gap,
                    width: rect.width - width - gap,
                    ..rect
                },
            )
        }
        Axis::Rows => {
            let gap = gap.min(rect.height);
            let height = ((rect.height - gap) * ratio).floor();
            (
                Rect { height, ..rect },
                Rect {
                    y: rect.y + height + gap,
                    height: rect.height - height - gap,
                    ..rect
                },
            )
        }
    }
}
impl Node {
    fn any(&self, f: &impl Fn(PaneId) -> bool) -> bool {
        match self {
            Self::Pane(id) => f(*id),
            Self::Split { first, second, .. } => first.any(f) || second.any(f),
        }
    }
    fn contains(&self, id: PaneId) -> bool {
        match self {
            Self::Pane(p) => *p == id,
            Self::Split { first, second, .. } => first.contains(id) || second.contains(id),
        }
    }
    fn adjust(&mut self, id: PaneId, axis: Axis, delta: f32) -> bool {
        let Self::Split {
            first,
            second,
            ratio,
            axis: split,
            ..
        } = self
        else {
            return false;
        };
        let left = first.contains(id);
        let child = if left { first } else { second };
        if child.adjust(id, axis, delta) {
            return true;
        }
        if *split != axis {
            return false;
        }
        *ratio = (*ratio + delta).clamp(0.1, 0.9);
        true
    }
    fn valid(&self) -> bool {
        match self {
            Self::Pane(_) => true,
            Self::Split {
                first,
                second,
                ratio,
                ..
            } => *ratio > 0. && *ratio < 1. && first.valid() && second.valid(),
        }
    }
    fn ids(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Pane(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.ids(out);
                second.ids(out);
            }
        }
    }
    fn split(&mut self, target: PaneId, new: PaneId, axis: Axis) -> bool {
        match self {
            Self::Pane(id) if *id == target => {
                *self = Self::Split {
                    axis,
                    ratio: 0.5,
                    first: Box::new(Self::Pane(target)),
                    second: Box::new(Self::Pane(new)),
                };
                true
            }
            Self::Split { first, second, .. } => {
                first.split(target, new, axis) || second.split(target, new, axis)
            }
            _ => false,
        }
    }
    fn remove(self, target: PaneId) -> Option<Self> {
        match self {
            Self::Pane(id) => (id != target).then_some(Self::Pane(id)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.remove(target), second.remove(target)) {
                (Some(first), Some(second)) => Some(Self::Split {
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (first, second) => first.or(second),
            },
        }
    }
    fn layout(&self, rect: Rect, gap: f32, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Self::Pane(id) => out.push((*id, rect)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (a, b) = divide(*axis, *ratio, rect, gap);
                first.layout(a, gap, out);
                second.layout(b, gap, out);
            }
        }
    }
    fn divider(&self, rect: Rect, gap: f32, x: f32, y: f32, slop: f32) -> Option<Divider> {
        let Self::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return None;
        };
        let (a, b) = divide(*axis, *ratio, rect, gap);
        let hit = rect.contains(x, y)
            && match axis {
                Axis::Columns => x >= a.x + a.width - slop && x < b.x + slop,
                Axis::Rows => y >= a.y + a.height - slop && y < b.y + slop,
            };
        if hit {
            return Some(Divider {
                path: Vec::new(),
                axis: *axis,
                rect,
            });
        }
        let (child, area, side) = if a.contains(x, y) {
            (first, a, false)
        } else {
            (second, b, true)
        };
        let mut found = child.divider(area, gap, x, y, slop)?;
        found.path.insert(0, side);
        Some(found)
    }
    fn dividers(&self, rect: Rect, gap: f32, out: &mut Vec<(Axis, Rect)>) {
        if let Self::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        {
            let (a, b) = divide(*axis, *ratio, rect, gap);
            let bounds = match axis {
                Axis::Columns => Rect {
                    x: a.x + a.width,
                    width: b.x - a.x - a.width,
                    ..rect
                },
                Axis::Rows => Rect {
                    y: a.y + a.height,
                    height: b.y - a.y - a.height,
                    ..rect
                },
            };
            out.push((*axis, bounds));
            first.dividers(a, gap, out);
            second.dividers(b, gap, out);
        }
    }
    fn set_ratio(&mut self, path: &[bool], value: f32) {
        match self {
            Self::Split { ratio, .. } if path.is_empty() => *ratio = value,
            Self::Split { first, second, .. } => {
                let child = if path[0] { second } else { first };
                child.set_ratio(&path[1..], value);
            }
            Self::Pane(_) => (),
        }
    }
}
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct Tab {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: Option<[u8; 3]>,
    #[serde(skip)]
    pub maximized: bool,
    root: Node,
    pub active: PaneId,
}
impl Tab {
    pub fn has_activity(&self, f: impl Fn(PaneId) -> bool) -> bool {
        self.root.any(&f)
    }
    pub fn ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.root.ids(&mut ids);
        ids
    }
}
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct Workspace {
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
}
impl Workspace {
    pub fn new(id: PaneId) -> Self {
        Self {
            tabs: vec![Tab {
                name: String::new(),
                color: None,
                maximized: false,
                root: Node::Pane(id),
                active: id,
            }],
            active_tab: 0,
        }
    }
    pub fn visible(&self, id: PaneId) -> bool {
        let t = &self.tabs[self.active_tab];
        if t.maximized {
            t.active == id
        } else {
            t.root.contains(id)
        }
    }
    pub fn equalize(&mut self, divider: &Divider) {
        self.tabs[self.active_tab]
            .root
            .set_ratio(&divider.path, 0.5);
    }
    pub fn adjust(&mut self, axis: Axis, delta: f32) {
        let tab = &mut self.tabs[self.active_tab];
        tab.root.adjust(tab.active, axis, delta);
    }
    pub fn move_tab(&mut self, index: usize) {
        if index < self.tabs.len() && index != self.active_tab {
            let tab = self.tabs.remove(self.active_tab);
            self.tabs.insert(index, tab);
            self.active_tab = index;
        }
    }
    pub fn focus_direction(&mut self, rect: Rect, gap: f32, axis: Axis, positive: bool) {
        let layout = self.placements(rect, gap);
        let project = |r: Rect| match axis {
            Axis::Columns => (r.x, r.width, r.y, r.height),
            Axis::Rows => (r.y, r.height, r.x, r.width),
        };
        let Some((_, r)) = layout.iter().find(|(id, _)| *id == self.active()) else {
            return;
        };
        let (a, w, b, h) = project(*r);
        let best = layout
            .iter()
            .filter_map(|(id, r)| {
                let (x, width, y, height) = project(*r);
                let distance = if positive { x - a - w } else { a - x - width };
                let overlap = (b + h).min(y + height) - b.max(y);
                (distance >= -0.01 && overlap > 0. && *id != self.active())
                    .then_some((*id, distance, overlap))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1).then(b.2.total_cmp(&a.2)));
        if let Some((id, ..)) = best {
            self.focus(id);
        }
    }
    pub fn active(&self) -> PaneId {
        self.tabs[self.active_tab].active
    }
    pub fn count(&self) -> usize {
        self.tabs.iter().map(|tab| tab.ids().len()).sum()
    }
    pub fn add_tab(&mut self, id: PaneId) {
        self.tabs.push(Tab {
            name: String::new(),
            color: None,
            maximized: false,
            root: Node::Pane(id),
            active: id,
        });
        self.active_tab = self.tabs.len() - 1;
    }
    pub fn split(&mut self, id: PaneId, axis: Axis) {
        let tab = &mut self.tabs[self.active_tab];
        tab.maximized = false;
        tab.root.split(tab.active, id, axis);
        tab.active = id;
    }
    pub fn focus(&mut self, id: PaneId) -> bool {
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if tab.root.contains(id) {
                tab.active = id;
                self.active_tab = index;
                return true;
            }
        }
        false
    }
    pub fn cycle_tab(&mut self, forward: bool) {
        let n = self.tabs.len();
        self.active_tab = (self.active_tab + if forward { 1 } else { n - 1 }) % n;
    }
    pub fn cycle_pane(&mut self, forward: bool) {
        let tab = &mut self.tabs[self.active_tab];
        let ids = tab.ids();
        let index = ids.iter().position(|id| *id == tab.active).unwrap_or(0);
        tab.active = ids[(index + if forward { 1 } else { ids.len() - 1 }) % ids.len()];
    }
    pub fn close(&mut self, id: PaneId) {
        let Some(index) = self.tabs.iter().position(|tab| tab.root.contains(id)) else {
            return;
        };
        let old = self.tabs.remove(index);
        if let Some(root) = old.root.remove(id) {
            let mut ids = Vec::new();
            root.ids(&mut ids);
            self.tabs.insert(
                index,
                Tab {
                    root,
                    name: old.name,
                    color: old.color,
                    maximized: false,
                    active: if old.active == id { ids[0] } else { old.active },
                },
            );
        } else if index < self.active_tab {
            self.active_tab -= 1;
        }
        self.active_tab = self.active_tab.min(self.tabs.len().saturating_sub(1));
    }
    /// Gaps between panes, using the same geometry as layout and drag hit testing.
    pub fn dividers(&self, rect: Rect, gap: f32) -> Vec<(Axis, Rect)> {
        let mut out = Vec::new();
        if let Some(tab) = self.tabs.get(self.active_tab) {
            if tab.maximized {
                return out;
            }
            tab.root.dividers(rect, gap, &mut out);
        }
        out
    }
    /// The split boundary of the active tab under a point, with `slop` extra pixels
    /// of grab area on each side of the gap.
    pub fn divider_at(&self, rect: Rect, gap: f32, x: f32, y: f32, slop: f32) -> Option<Divider> {
        self.tabs
            .get(self.active_tab)
            .filter(|t| !t.maximized)?
            .root
            .divider(rect, gap, x, y, slop)
    }
    /// Move a divider to a pointer position, keeping both sides at least `min` pixels
    /// where the split is large enough to allow it.
    pub fn drag(&mut self, divider: &Divider, gap: f32, x: f32, y: f32, min: f32) {
        let (start, length, position) = match divider.axis {
            Axis::Columns => (divider.rect.x, divider.rect.width, x),
            Axis::Rows => (divider.rect.y, divider.rect.height, y),
        };
        let space = length - gap.min(length);
        if space <= 0.0 {
            return;
        }
        let bound = (min / space).min(0.5);
        let ratio = ((position - start - gap / 2.0) / space).clamp(bound, 1.0 - bound);
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.root.set_ratio(&divider.path, ratio);
        }
    }
    pub fn placements(&self, rect: Rect, gap: f32) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        if let Some(tab) = self.tabs.get(self.active_tab) {
            if tab.maximized {
                return vec![(tab.active, rect)];
            }
            tab.root.layout(rect, gap, &mut out);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_close_preserves_other_panes_and_focus() {
        let mut w = Workspace::new(1);
        w.split(2, Axis::Columns);
        w.split(3, Axis::Rows);
        assert_eq!(w.tabs[0].ids(), [1, 2, 3]);
        w.close(2);
        assert_eq!(w.active(), 3);
        w.close(3);
        assert_eq!(w.active(), 1);
        w.add_tab(4);
        w.focus(1);
        w.close(4);
        assert_eq!(w.active(), 1);
        w.close(1);
        assert!(w.tabs.is_empty());
    }
    #[test]
    fn panes_partition_scaled_area_without_overlap() {
        let mut w = Workspace::new(1);
        w.split(2, Axis::Columns);
        w.split(3, Axis::Rows);
        for size in [1.0, 327.0, 1060.0] {
            let rect = Rect {
                x: 11.0,
                y: 32.0,
                width: size,
                height: size,
            };
            let p = w.placements(rect, 6.0);
            for (i, (_, a)) in p.iter().enumerate() {
                assert!(a.width >= 0.0 && a.height >= 0.0);
                assert!(
                    a.x + a.width <= rect.x + rect.width && a.y + a.height <= rect.y + rect.height
                );
                for (_, b) in &p[i + 1..] {
                    assert!(
                        a.x + a.width <= b.x
                            || b.x + b.width <= a.x
                            || a.y + a.height <= b.y
                            || b.y + b.height <= a.y
                    );
                }
            }
        }
    }
    #[test]
    fn dragging_nested_dividers_resizes_only_their_split() {
        let mut w = Workspace::new(1);
        w.split(2, Axis::Columns);
        w.split(3, Axis::Rows);
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: 206.0,
            height: 106.0,
        };
        let placed = |w: &Workspace| w.placements(rect, 6.0);
        assert_eq!(placed(&w)[0].1.width, 100.0);
        // Gap between the columns is x = 100..106; nothing to grab inside a pane.
        assert!(w.divider_at(rect, 6.0, 50.0, 50.0, 2.0).is_none());
        let outer = w.divider_at(rect, 6.0, 103.0, 10.0, 2.0).unwrap();
        assert_eq!(outer.axis, Axis::Columns);
        w.drag(&outer, 6.0, 53.0, 10.0, 20.0);
        let p = placed(&w);
        assert_eq!(p[0].1.width, 50.0);
        assert_eq!(p[1].1.x, 56.0);
        assert_eq!(p[1].1.height, p[2].1.height);
        // The nested row split lives in the right column at y = 50..56.
        let inner = w.divider_at(rect, 6.0, 120.0, 53.0, 2.0).unwrap();
        assert_eq!(inner.axis, Axis::Rows);
        w.drag(&inner, 6.0, 120.0, -500.0, 20.0);
        let p = placed(&w);
        assert_eq!(p[1].1.height, 20.0);
        assert_eq!(p[0].1.width, 50.0);
        // Closing a pane keeps the surviving split's ratio.
        w.close(3);
        assert_eq!(placed(&w)[0].1.width, 50.0);
    }
    #[test]
    fn cycling_tabs_restores_each_tabs_last_focused_pane() {
        let mut w = Workspace::new(1);
        w.split(2, Axis::Columns);
        w.add_tab(3);
        w.cycle_tab(false);
        assert_eq!(w.active(), 2);
        w.cycle_pane(false);
        assert_eq!(w.active(), 1);
        w.cycle_tab(true);
        assert_eq!(w.active(), 3);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SavedLayout {
    pub workspace: Workspace,
    pub directories: Vec<(PaneId, std::path::PathBuf)>,
}
impl SavedLayout {
    pub fn validate(&self) -> anyhow::Result<()> {
        use anyhow::ensure;
        let w = &self.workspace;
        ensure!(
            w.tabs.len() <= MAX_TABS && w.active_tab < w.tabs.len() && w.count() <= MAX_PANES,
            "Invalid workspace size or focus"
        );
        let mut ids = std::collections::BTreeSet::new();
        for tab in &w.tabs {
            ensure!(
                tab.root.valid()
                    && tab.root.contains(tab.active)
                    && tab.name.len() <= 128
                    && !tab.name.chars().any(char::is_control),
                "Invalid tab"
            );
            for id in tab.ids() {
                ensure!(
                    id > 0 && id < i64::MAX as u64 && ids.insert(id),
                    "Invalid pane ID"
                );
            }
        }
        for (id, path) in &self.directories {
            ensure!(
                ids.remove(id) && path.is_absolute() && path.is_dir(),
                "Invalid workspace directory for pane {id}"
            );
        }
        ensure!(ids.is_empty(), "Missing pane directory");
        Ok(())
    }
    pub fn save(&self, path: &std::path::Path) -> anyhow::Result<()> {
        use std::io::Write;
        self.validate()?;
        let data = toml::to_string(self)?;
        anyhow::ensure!(data.len() <= 65536, "Workspace too large");
        let parent = path.parent().unwrap();
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(data.as_bytes())?;
        if path.try_exists()? {
            anyhow::ensure!(
                path.is_file() && !path.is_symlink(),
                "Workspace must be a regular file"
            );
            let _ = Self::read(path)?;
            file.persist(path)?;
        } else {
            file.persist_noclobber(path)?;
        }
        Ok(())
    }
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let layout = Self::read(path)?;
        layout.validate()?;
        Ok(layout)
    }
    fn read(path: &std::path::Path) -> anyhow::Result<Self> {
        use std::io::Read;
        anyhow::ensure!(path.is_file(), "Expected a workspace file");
        let mut data = String::new();
        std::fs::File::open(path)?
            .take(65537)
            .read_to_string(&mut data)?;
        anyhow::ensure!(data.len() <= 65536, "Workspace too large");
        Ok(toml::from_str(&data)?)
    }
}

#[test]
fn workspace_round_trip_and_controls() {
    let mut w = Workspace::new(4);
    w.split(5, Axis::Columns);
    w.split(6, Axis::Rows);
    let rect = Rect {
        x: 0.,
        y: 0.,
        width: 800.,
        height: 600.,
    };
    w.focus_direction(rect, 4., Axis::Rows, false);
    assert_eq!(w.active(), 5);
    w.adjust(Axis::Columns, 0.1);
    assert!(w.placements(rect, 4.)[0].1.width > 400.);
    w.tabs[0].maximized = true;
    assert_eq!(w.placements(rect, 4.), vec![(5, rect)]);
    assert!(w.dividers(rect, 4.).is_empty());
    w.add_tab(7);
    w.move_tab(0);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("layout.toml");
    let mut saved = SavedLayout {
        workspace: w,
        directories: (4..=7).map(|i| (i, dir.path().to_owned())).collect(),
    };
    saved.save(&file).unwrap();
    let restored = SavedLayout::load(&file).unwrap();
    assert_eq!(restored.workspace.active(), 7);
    assert!(!restored.workspace.tabs[1].maximized);
    saved.directories[0].0 = 5;
    assert!(saved.validate().is_err());
}
