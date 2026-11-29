use crate::model::PaneId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MIN_SPLIT_RATIO: f32 = 0.1;
pub const MAX_SPLIT_RATIO: f32 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    /// Side-by-side split (left / right).
    Horizontal,
    /// Stacked split (top / bottom).
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitBranch {
    First,
    Second,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    pub fn center_x(&self) -> f32 {
        self.x + self.width * 0.5
    }

    pub fn center_y(&self) -> f32 {
        self.y + self.height * 0.5
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LayoutError {
    #[error("pane {0} not found in split tree")]
    PaneNotFound(PaneId),
    #[error("cannot close the last remaining pane in a tab")]
    CannotCloseLastPane,
    #[error("invalid split path")]
    InvalidSplitPath,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SplitNode {
    Leaf {
        pane_id: PaneId,
    },
    Split {
        axis: SplitAxis,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn contains(&self, target: PaneId) -> bool {
        match self {
            SplitNode::Leaf { pane_id } => *pane_id == target,
            SplitNode::Split { first, second, .. } => {
                first.contains(target) || second.contains(target)
            }
        }
    }

    pub fn first_pane(&self) -> PaneId {
        match self {
            SplitNode::Leaf { pane_id } => *pane_id,
            SplitNode::Split { first, .. } => first.first_pane(),
        }
    }

    pub fn pane_ids(&self, out: &mut Vec<PaneId>) {
        match self {
            SplitNode::Leaf { pane_id } => out.push(*pane_id),
            SplitNode::Split { first, second, .. } => {
                first.pane_ids(out);
                second.pane_ids(out);
            }
        }
    }

    fn split(&mut self, target: PaneId, axis: SplitAxis, new_pane: PaneId) -> bool {
        match self {
            SplitNode::Leaf { pane_id } if *pane_id == target => {
                let existing = *pane_id;
                *self = SplitNode::Split {
                    axis,
                    ratio: 0.5,
                    first: Box::new(SplitNode::Leaf { pane_id: existing }),
                    second: Box::new(SplitNode::Leaf { pane_id: new_pane }),
                };
                true
            }
            SplitNode::Leaf { .. } => false,
            SplitNode::Split { first, second, .. } => {
                first.split(target, axis, new_pane) || second.split(target, axis, new_pane)
            }
        }
    }

    fn compute_rects(&self, bounds: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            SplitNode::Leaf { pane_id } => out.push((*pane_id, bounds)),
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (r1, r2) = split_rect(bounds, *axis, *ratio);
                first.compute_rects(r1, out);
                second.compute_rects(r2, out);
            }
        }
    }

    fn resize_at(&mut self, path: &[SplitBranch], new_ratio: f32) -> Result<(), LayoutError> {
        match (path.split_first(), self) {
            (None, SplitNode::Split { ratio, .. }) => {
                *ratio = new_ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
                Ok(())
            }
            (Some((SplitBranch::First, rest)), SplitNode::Split { first, .. }) => {
                first.resize_at(rest, new_ratio)
            }
            (Some((SplitBranch::Second, rest)), SplitNode::Split { second, .. }) => {
                second.resize_at(rest, new_ratio)
            }
            _ => Err(LayoutError::InvalidSplitPath),
        }
    }

    /// Removes `target` if present inside a child of this node, collapsing the parent split.
    /// Returns `Some(fallback_focus_pane)` when removed.
    fn remove_child(&mut self, target: PaneId) -> Option<PaneId> {
        match self {
            SplitNode::Leaf { .. } => None,
            SplitNode::Split { first, second, .. } => {
                if matches!(first.as_ref(), SplitNode::Leaf { pane_id } if *pane_id == target) {
                    let replacement = std::mem::replace(
                        second.as_mut(),
                        SplitNode::Leaf { pane_id: target },
                    );
                    let focus = replacement.first_pane();
                    *self = replacement;
                    return Some(focus);
                }
                if matches!(second.as_ref(), SplitNode::Leaf { pane_id } if *pane_id == target) {
                    let replacement = std::mem::replace(
                        first.as_mut(),
                        SplitNode::Leaf { pane_id: target },
                    );
                    let focus = replacement.first_pane();
                    *self = replacement;
                    return Some(focus);
                }
                first
                    .remove_child(target)
                    .or_else(|| second.remove_child(target))
            }
        }
    }
}

pub fn split_rect(bounds: Rect, axis: SplitAxis, ratio: f32) -> (Rect, Rect) {
    let ratio = ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
    match axis {
        SplitAxis::Horizontal => {
            let w1 = bounds.width * ratio;
            let w2 = bounds.width - w1;
            (
                Rect::new(bounds.x, bounds.y, w1, bounds.height),
                Rect::new(bounds.x + w1, bounds.y, w2, bounds.height),
            )
        }
        SplitAxis::Vertical => {
            let h1 = bounds.height * ratio;
            let h2 = bounds.height - h1;
            (
                Rect::new(bounds.x, bounds.y, bounds.width, h1),
                Rect::new(bounds.x, bounds.y + h1, bounds.width, h2),
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitTree {
    pub root: SplitNode,
    #[serde(default)]
    pub zoomed_pane: Option<PaneId>,
}

impl SplitTree {
    pub fn single(pane_id: PaneId) -> Self {
        Self {
            root: SplitNode::Leaf { pane_id },
            zoomed_pane: None,
        }
    }

    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.root.pane_ids(&mut ids);
        ids
    }

    pub fn contains(&self, pane_id: PaneId) -> bool {
        self.root.contains(pane_id)
    }

    pub fn split(
        &mut self,
        target: PaneId,
        axis: SplitAxis,
        new_pane: PaneId,
    ) -> Result<(), LayoutError> {
        if !self.root.split(target, axis, new_pane) {
            return Err(LayoutError::PaneNotFound(target));
        }
        self.zoomed_pane = None;
        Ok(())
    }

    pub fn close(&mut self, target: PaneId) -> Result<PaneId, LayoutError> {
        if matches!(self.root, SplitNode::Leaf { pane_id } if pane_id == target) {
            return Err(LayoutError::CannotCloseLastPane);
        }
        let next = self
            .root
            .remove_child(target)
            .ok_or(LayoutError::PaneNotFound(target))?;
        if self.zoomed_pane == Some(target) {
            self.zoomed_pane = None;
        }
        Ok(next)
    }

    pub fn resize_split(&mut self, path: &[SplitBranch], ratio: f32) -> Result<(), LayoutError> {
        self.root.resize_at(path, ratio)
    }

    pub fn toggle_zoom(&mut self, pane_id: PaneId) -> Result<Option<PaneId>, LayoutError> {
        if !self.contains(pane_id) {
            return Err(LayoutError::PaneNotFound(pane_id));
        }
        if self.zoomed_pane == Some(pane_id) {
            self.zoomed_pane = None;
        } else {
            self.zoomed_pane = Some(pane_id);
        }
        Ok(self.zoomed_pane)
    }

    pub fn compute_rects(&self, bounds: Rect) -> Vec<(PaneId, Rect)> {
        if let Some(zoomed) = self.zoomed_pane
            && self.contains(zoomed)
        {
            return vec![(zoomed, bounds)];
        }
        let mut out = Vec::new();
        self.root.compute_rects(bounds, &mut out);
        out
    }

    pub fn focus_direction(&self, from: PaneId, dir: Direction) -> Option<PaneId> {
        let rects = self.compute_rects(Rect::new(0.0, 0.0, 1.0, 1.0));
        let (_, origin) = rects.iter().find(|(id, _)| *id == from)?;
        const EPS: f32 = 1e-4;

        let mut best: Option<(PaneId, f32)> = None;
        for (id, cand) in &rects {
            if *id == from {
                continue;
            }
            let (primary_gap, perp_overlap, perp_dist) = match dir {
                Direction::Right => {
                    let gap = cand.x - origin.right();
                    if gap < -EPS {
                        continue;
                    }
                    let overlap =
                        (origin.bottom().min(cand.bottom()) - origin.y.max(cand.y)).max(0.0);
                    (gap.max(0.0), overlap, (cand.center_y() - origin.center_y()).abs())
                }
                Direction::Left => {
                    let gap = origin.x - cand.right();
                    if gap < -EPS {
                        continue;
                    }
                    let overlap =
                        (origin.bottom().min(cand.bottom()) - origin.y.max(cand.y)).max(0.0);
                    (gap.max(0.0), overlap, (cand.center_y() - origin.center_y()).abs())
                }
                Direction::Down => {
                    let gap = cand.y - origin.bottom();
                    if gap < -EPS {
                        continue;
                    }
                    let overlap =
                        (origin.right().min(cand.right()) - origin.x.max(cand.x)).max(0.0);
                    (gap.max(0.0), overlap, (cand.center_x() - origin.center_x()).abs())
                }
                Direction::Up => {
                    let gap = origin.y - cand.bottom();
                    if gap < -EPS {
                        continue;
                    }
                    let overlap =
                        (origin.right().min(cand.right()) - origin.x.max(cand.x)).max(0.0);
                    (gap.max(0.0), overlap, (cand.center_x() - origin.center_x()).abs())
                }
            };

            if perp_overlap <= EPS {
                continue;
            }
            let score = primary_gap * 10.0 + perp_dist;
            if best.is_none_or(|(_, best_score)| score < best_score) {
                best = Some((*id, score));
            }
        }
        best.map(|(id, _)| id)
    }
}
