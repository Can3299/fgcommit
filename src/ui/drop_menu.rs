//! Floating dropdown primitive.
//!
//! [`DropMenu`] pairs an anchor widget with an optional menu. Only the anchor
//! takes part in layout, so opening or closing the menu never moves the
//! surrounding widgets; the menu renders in the overlay layer above them,
//! like a native dropdown.
//!
//! A left click outside the open menu or a mouse wheel scroll dismisses it
//! via the close message given to [`DropMenu::new`]. Menu entries are supplied
//! by the caller through [`DropMenu::menu`], so new actions slot in without
//! touching this file.

use iced::advanced::layout::{self, Layout};
use iced::advanced::mouse;
use iced::advanced::overlay;
use iced::advanced::renderer;
use iced::advanced::widget::{self, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::event::Event;
use iced::{Element, Length, Point, Rectangle, Size, Vector};

/// Gap between the anchor and the floating menu.
const MENU_GAP: f32 = 4.0;

/// Anchor widget with an optional floating menu rendered above other content.
pub struct DropMenu<'a, Message, Theme = iced::Theme, Renderer = iced::Renderer> {
    anchor: Element<'a, Message, Theme, Renderer>,
    menu: Option<Element<'a, Message, Theme, Renderer>>,
    on_close: Message,
}

impl<'a, Message, Theme, Renderer> DropMenu<'a, Message, Theme, Renderer> {
    /// Wrap `anchor`; `on_close` is published when an open menu should
    /// dismiss (outside click or mouse wheel scroll).
    pub fn new(
        anchor: impl Into<Element<'a, Message, Theme, Renderer>>,
        on_close: Message,
    ) -> Self {
        Self {
            anchor: anchor.into(),
            menu: None,
            on_close,
        }
    }

    /// Attach the floating menu shown while the dropdown is open.
    pub fn menu(mut self, menu: impl Into<Element<'a, Message, Theme, Renderer>>) -> Self {
        self.menu = Some(menu.into());
        self
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for DropMenu<'_, Message, Theme, Renderer>
where
    Renderer: renderer::Renderer,
    Message: Clone,
{
    fn size(&self) -> Size<Length> {
        self.anchor.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.anchor.as_widget().size_hint()
    }

    fn children(&self) -> Vec<widget::Tree> {
        let mut children = vec![widget::Tree::new(&self.anchor)];
        if let Some(menu) = self.menu.as_ref() {
            children.push(widget::Tree::new(menu));
        }
        children
    }

    fn diff(&self, tree: &mut widget::Tree) {
        if let Some(menu) = self.menu.as_ref() {
            tree.diff_children(&[&self.anchor, menu]);
        } else {
            tree.diff_children(&[&self.anchor]);
        }
    }

    fn layout(
        &mut self,
        tree: &mut widget::Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        match tree.children.first_mut() {
            Some(child) => self.anchor.as_widget_mut().layout(child, renderer, limits),
            None => layout::Node::new(Size::ZERO),
        }
    }

    fn update(
        &mut self,
        tree: &mut widget::Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Some(child) = tree.children.first_mut() {
            self.anchor.as_widget_mut().update(
                child, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &widget::Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        match tree.children.first() {
            Some(child) => self
                .anchor
                .as_widget()
                .mouse_interaction(child, layout, cursor, viewport, renderer),
            None => mouse::Interaction::None,
        }
    }

    fn operate(
        &mut self,
        tree: &mut widget::Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        if let Some(child) = tree.children.first_mut() {
            self.anchor
                .as_widget_mut()
                .operate(child, layout, renderer, operation);
        }
    }

    fn draw(
        &self,
        tree: &widget::Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if let Some(child) = tree.children.first() {
            self.anchor
                .as_widget()
                .draw(child, renderer, theme, style, layout, cursor, viewport);
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut widget::Tree,
        layout: Layout<'b>,
        _renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let menu = self.menu.as_mut()?;
        let menu_tree = tree.children.get_mut(1)?;
        let bounds = layout.bounds();
        let anchor = Rectangle::new(
            Point::new(bounds.x + translation.x, bounds.y + translation.y),
            bounds.size(),
        );
        Some(overlay::Element::new(Box::new(MenuOverlay {
            menu,
            tree: menu_tree,
            anchor,
            viewport: *viewport,
            on_close: self.on_close.clone(),
        })))
    }
}

/// Floating menu rendered in the overlay layer above other widgets.
struct MenuOverlay<'a, 'b, Message, Theme, Renderer> {
    menu: &'b mut Element<'a, Message, Theme, Renderer>,
    tree: &'b mut widget::Tree,
    anchor: Rectangle,
    viewport: Rectangle,
    on_close: Message,
}

impl<Message, Theme, Renderer> overlay::Overlay<Message, Theme, Renderer>
    for MenuOverlay<'_, '_, Message, Theme, Renderer>
where
    Renderer: renderer::Renderer,
    Message: Clone,
{
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        let limits = layout::Limits::new(Size::ZERO, Size::new(self.anchor.width, bounds.height));
        let node = self
            .menu
            .as_widget_mut()
            .layout(self.tree, renderer, &limits);
        let height = node.size().height;
        let below = self.anchor.y + self.anchor.height + MENU_GAP;
        let bottom = self.viewport.y + self.viewport.height;
        let y = if below + height > bottom {
            (self.anchor.y - MENU_GAP - height).max(self.viewport.y)
        } else {
            below
        };
        node.move_to(Point::new(self.anchor.x, y))
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        let bounds = layout.bounds();
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if !cursor.is_over(bounds) {
                    shell.publish(self.on_close.clone());
                    shell.capture_event();
                    return;
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { .. }) => {
                shell.publish(self.on_close.clone());
                return;
            }
            _ => {}
        }
        self.menu.as_widget_mut().update(
            self.tree, event, layout, cursor, renderer, clipboard, shell, &bounds,
        );
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        let bounds = layout.bounds();
        self.menu
            .as_widget()
            .draw(self.tree, renderer, theme, style, layout, cursor, &bounds);
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let bounds = layout.bounds();
        self.menu
            .as_widget()
            .mouse_interaction(self.tree, layout, cursor, &bounds, renderer)
    }
}
