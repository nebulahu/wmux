use wmux_protocol::layout::{Direction, LayoutError, Rect, SplitAxis, SplitTree};
use wmux_protocol::model::PaneId;

#[test]
fn single_pane_occupies_full_bounds() {
    let p1 = PaneId::new();
    let tree = SplitTree::single(p1);
    let rects = tree.compute_rects(Rect::new(0.0, 0.0, 1000.0, 600.0));
    assert_eq!(rects.len(), 1);
    assert_eq!(rects[0].0, p1);
    assert_eq!(rects[0].1, Rect::new(0.0, 0.0, 1000.0, 600.0));
}

#[test]
fn horizontal_and_vertical_nested_splits_divide_space_accurately() {
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let p3 = PaneId::new();
    let mut tree = SplitTree::single(p1);

    tree.split(p1, SplitAxis::Horizontal, p2).unwrap();
    tree.split(p2, SplitAxis::Vertical, p3).unwrap();

    let rects = tree.compute_rects(Rect::new(0.0, 0.0, 1000.0, 600.0));
    assert_eq!(rects.len(), 3);
    assert_eq!(rects[0], (p1, Rect::new(0.0, 0.0, 500.0, 600.0)));
    assert_eq!(rects[1], (p2, Rect::new(500.0, 0.0, 500.0, 300.0)));
    assert_eq!(rects[2], (p3, Rect::new(500.0, 300.0, 500.0, 300.0)));
}

#[test]
fn resize_clamps_ratio_within_safe_bounds() {
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let mut tree = SplitTree::single(p1);
    tree.split(p1, SplitAxis::Horizontal, p2).unwrap();

    tree.resize_split(&[], 0.99).unwrap();
    let rects = tree.compute_rects(Rect::new(0.0, 0.0, 1000.0, 500.0));
    assert_eq!(rects[0].1.width, 900.0);
    assert_eq!(rects[1].1.width, 100.0);

    tree.resize_split(&[], 0.01).unwrap();
    let rects = tree.compute_rects(Rect::new(0.0, 0.0, 1000.0, 500.0));
    assert_eq!(rects[0].1.width, 100.0);
    assert_eq!(rects[1].1.width, 900.0);
}

#[test]
fn closing_pane_collapses_parent_and_returns_sibling_focus() {
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let p3 = PaneId::new();
    let mut tree = SplitTree::single(p1);
    tree.split(p1, SplitAxis::Horizontal, p2).unwrap();
    tree.split(p2, SplitAxis::Vertical, p3).unwrap();

    let next_focus = tree.close(p3).unwrap();
    assert_eq!(next_focus, p2);
    let rects = tree.compute_rects(Rect::new(0.0, 0.0, 1000.0, 600.0));
    assert_eq!(rects.len(), 2);
    assert_eq!(rects[0], (p1, Rect::new(0.0, 0.0, 500.0, 600.0)));
    assert_eq!(rects[1], (p2, Rect::new(500.0, 0.0, 500.0, 600.0)));

    let err = SplitTree::single(p1).close(p1).unwrap_err();
    assert_eq!(err, LayoutError::CannotCloseLastPane);
}

#[test]
fn focus_direction_navigates_geometrically_across_nested_splits() {
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let p3 = PaneId::new();
    let mut tree = SplitTree::single(p1);
    tree.split(p1, SplitAxis::Horizontal, p2).unwrap();
    tree.split(p2, SplitAxis::Vertical, p3).unwrap();

    assert_eq!(tree.focus_direction(p1, Direction::Right), Some(p2));
    assert_eq!(tree.focus_direction(p2, Direction::Down), Some(p3));
    assert_eq!(tree.focus_direction(p3, Direction::Up), Some(p2));
    assert_eq!(tree.focus_direction(p3, Direction::Left), Some(p1));
    assert_eq!(tree.focus_direction(p1, Direction::Left), None);
}

#[test]
fn toggle_zoom_expands_pane_to_full_bounds_and_restores_layout() {
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let mut tree = SplitTree::single(p1);
    tree.split(p1, SplitAxis::Horizontal, p2).unwrap();
    tree.resize_split(&[], 0.3).unwrap();

    assert_eq!(tree.toggle_zoom(p2).unwrap(), Some(p2));
    let zoomed = tree.compute_rects(Rect::new(0.0, 0.0, 1000.0, 600.0));
    assert_eq!(zoomed, vec![(p2, Rect::new(0.0, 0.0, 1000.0, 600.0))]);

    assert_eq!(tree.toggle_zoom(p2).unwrap(), None);
    let restored = tree.compute_rects(Rect::new(0.0, 0.0, 1000.0, 600.0));
    assert_eq!(restored.len(), 2);
    assert_eq!(restored[0].1.width, 300.0);
    assert_eq!(restored[1].1.width, 700.0);
}
