//! Rows of a scrolling list that cost next to nothing while out of sight.
//!
//! The sidebar's rows are of several kinds in several groups, which GPUI's
//! own lists don't take. Each is a [`row`] instead: once it has been
//! measured, only its height is laid out, and it is built when that turns
//! out to be in view.

use gpui_kit::{
    AnyElement, App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, ParentElement as _, Pixels, Style, Styled as _,
    Window, div, relative, size,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hash;
use std::rc::Rc;

/// How tall each row was when last drawn, and the `look` it had then (what
/// its height depends on: one that has changed is measured again).
pub struct Heights<K, L>(Rc<RefCell<HashMap<K, (L, Pixels)>>>);

impl<K, L> Clone for Heights<K, L> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K, L> Default for Heights<K, L> {
    fn default() -> Self {
        Self(Default::default())
    }
}

type Build = Box<dyn FnOnce(&mut Window, &mut App) -> AnyElement>;

pub struct Row<K, L> {
    key: K,
    look: L,
    heights: Heights<K, L>,
    keep: bool,
    build: Option<Build>,
}

/// A row as wide as its list, built only in view. With `keep` it is always
/// built (one with the keyboard's focus in it, say).
pub fn row<K, L>(
    key: K,
    look: L,
    heights: &Heights<K, L>,
    keep: bool,
    build: impl FnOnce(&mut Window, &mut App) -> AnyElement + 'static,
) -> Row<K, L> {
    Row {
        key,
        look,
        heights: heights.clone(),
        keep,
        build: Some(Box::new(build)),
    }
}

impl<K: Hash + Eq + Clone + 'static, L: PartialEq + Clone + 'static> Row<K, L> {
    fn built(&mut self, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let build = self.build.take()?;
        Some(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(build(window, cx))
                .into_any_element(),
        )
    }

    fn measured(&self, height: Pixels) {
        let row = (self.look.clone(), height);
        self.heights.0.borrow_mut().insert(self.key.clone(), row);
    }
}

impl<K: Hash + Eq + Clone + 'static, L: PartialEq + Clone + 'static> IntoElement for Row<K, L> {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl<K: Hash + Eq + Clone + 'static, L: PartialEq + Clone + 'static> Element for Row<K, L> {
    /// The row, if it was built to be measured; else the height it had.
    type RequestLayoutState = Result<AnyElement, Pixels>;
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let known = self
            .heights
            .0
            .borrow()
            .get(&self.key)
            .filter(|(look, _)| *look == self.look && !self.keep)
            .map(|(_, height)| *height);
        if known.is_none()
            && let Some(mut row) = self.built(window, cx)
        {
            return (row.request_layout(window, cx), Ok(row));
        }
        let height = known.unwrap_or_default();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = height.into();
        style.flex_shrink = 0.;
        (window.request_layout(style, [], cx), Err(height))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        row: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let known = match row {
            Ok(_) => {
                self.measured(bounds.size.height);
                let mut row = std::mem::replace(row, Err(bounds.size.height)).ok()?;
                row.prepaint(window, cx);
                return Some(row);
            }
            Err(height) => *height,
        };
        if !bounds.intersects(&window.content_mask().bounds) {
            return None;
        }
        let mut row = self.built(window, cx)?;
        let space = size(
            AvailableSpace::Definite(bounds.size.width),
            AvailableSpace::MinContent,
        );
        let height = row.layout_as_root(space, window, cx).height;
        // Not the height it had: this frame is laid out wrong, the next
        // isn't.
        if (height - known).abs() > Pixels::from(0.5) {
            self.measured(height);
            let view = window.current_view();
            window.on_next_frame(move |_, cx| cx.notify(view));
        }
        row.prepaint_at(bounds.origin, window, cx);
        Some(row)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        row: &mut Option<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(row) = row {
            row.paint(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{
        InteractiveElement as _, Render, ScrollHandle, StatefulInteractiveElement as _,
        TestAppContext, point, px,
    };

    struct List {
        heights: Heights<usize, bool>,
        scroll: ScrollHandle,
        tall: bool,
        built: Rc<RefCell<Vec<usize>>>,
    }

    impl Render for List {
        fn render(&mut self, _: &mut Window, _: &mut gpui_kit::Context<Self>) -> impl IntoElement {
            self.built.borrow_mut().clear();
            div()
                .id("list")
                .h(px(100.))
                .w(px(100.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .children((0..50).map(|ix| {
                    let (built, tall) = (self.built.clone(), self.tall);
                    row(ix, false, &self.heights, ix == 40, move |_, _| {
                        built.borrow_mut().push(ix);
                        let height = if tall && ix == 0 { 60. } else { 20. };
                        div().h(px(height)).into_any_element()
                    })
                }))
        }
    }

    #[gpui_kit::test]
    fn only_rows_in_view_are_built(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| List {
            heights: Default::default(),
            scroll: Default::default(),
            tall: false,
            built: Default::default(),
        });
        let draw = |cx: &mut gpui_kit::VisualTestContext, f: &dyn Fn(&mut List)| {
            view.update(cx, |list, cx| {
                f(list);
                cx.notify();
            });
            cx.run_until_parked();
            view.update(cx, |list, _| {
                let mut built = list.built.borrow().clone();
                built.sort();
                (built, list.scroll.max_offset().y)
            })
        };
        // Known heights: those in view, and the one that is kept.
        assert_eq!(draw(cx, &|_| ()), (vec![0, 1, 2, 3, 4, 40], px(900.)));
        let (built, _) = draw(cx, &|list| list.scroll.set_offset(point(px(0.), px(-200.))));
        assert_eq!(built, [10, 11, 12, 13, 14, 40]);
        // One that has grown is measured again once it is seen.
        draw(cx, &|list| {
            list.tall = true;
            list.scroll.set_offset(point(px(0.), px(0.)));
        });
        let (_, max) = draw(cx, &|_| ());
        assert_eq!(max, px(940.));
    }
}
