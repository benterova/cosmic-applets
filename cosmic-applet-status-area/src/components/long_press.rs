// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

//! A long press with a finger on a normal widget, which a finger cannot right click.
//!
//! The content handles taps itself. Once the press is long enough, the content is told that the
//! finger was lost, so a button under the finger does not fire as well.

use cosmic::{
    Element, Renderer, Theme,
    applet::cosmic_panel_config::PanelAnchor,
    cosmic_config::{self, ConfigGet},
    iced::core::{
        Clipboard, Event, Layout, Length, Point, Rectangle, Shell, Size, Vector, Widget, layout,
        mouse, overlay, renderer, touch,
        widget::{Operation, Tree, tree},
        window,
    },
};
use std::time::{Duration, Instant};

const LONG_PRESS: Duration = Duration::from_millis(500);
/// In tablet mode the compositor holds a touch on the top panel back for up to 450 ms. A quick
/// tap arrives as press and release together, so only a short wait is left for us.
const HELD_LONG_PRESS: Duration = Duration::from_millis(50);
/// Movement below this still counts as holding still. Half an icon: a finger rolls and trembles
/// more on the edge of the screen than in the middle.
const SLOP: f32 = 20.0;

fn delay(desktop_mode: bool, anchor: PanelAnchor) -> Duration {
    if !desktop_mode && matches!(anchor, PanelAnchor::Top) {
        HELD_LONG_PRESS
    } else {
        LONG_PRESS
    }
}

fn desktop_mode() -> bool {
    cosmic_config::Config::new("io.github.cosmic_ext.Tablet", 1)
        .and_then(|config| config.get::<bool>("desktop_mode"))
        .unwrap_or(false)
}

#[derive(Default)]
struct State {
    press: Option<Press>,
    /// The finger whose long press was answered, while it is still down.
    answered: Option<touch::Finger>,
}

struct Press {
    finger: touch::Finger,
    start: Point,
    due: Instant,
}

impl State {
    /// Follows the fingers. Returns true when the press has become a long press.
    fn update(&mut self, event: &Event, over: bool, delay: impl FnOnce() -> Duration) -> bool {
        match event {
            Event::Touch(touch::Event::FingerPressed { id, position }) => {
                self.answered = None;
                // A second finger ends the press.
                self.press = (self.press.is_none() && over).then(|| Press {
                    finger: *id,
                    start: *position,
                    due: Instant::now() + delay(),
                });
            }
            Event::Touch(touch::Event::FingerMoved { id, position }) => {
                if self.press.as_ref().is_some_and(|press| {
                    press.finger == *id && press.start.distance(*position) > SLOP
                }) {
                    self.press = None;
                }
            }
            Event::Touch(
                touch::Event::FingerLifted { id, .. } | touch::Event::FingerLost { id, .. },
            ) => {
                if self.press.as_ref().is_some_and(|press| press.finger == *id) {
                    self.press = None;
                }
                if self.answered == Some(*id) {
                    self.answered = None;
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                if let Some(press) = self.press.take_if(|press| *now >= press.due) {
                    self.answered = Some(press.finger);
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    /// The toolkit makes a right click of a finger that rests a little longer. It is the same
    /// long press, and would close the menu again.
    fn is_same_press(&self, event: &Event) -> bool {
        self.answered.is_some()
            && matches!(
                event,
                Event::Mouse(
                    mouse::Event::ButtonPressed(mouse::Button::Right)
                        | mouse::Event::ButtonReleased(mouse::Button::Right)
                )
            )
    }
}

pub struct LongPress<'a, Message> {
    content: Element<'a, Message>,
    message: Message,
    anchor: PanelAnchor,
}

pub fn long_press<'a, Message>(
    content: impl Into<Element<'a, Message>>,
    anchor: PanelAnchor,
    message: Message,
) -> LongPress<'a, Message> {
    LongPress {
        content: content.into(),
        message,
        anchor,
    }
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for LongPress<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let anchor = self.anchor;
        let long = state.update(event, cursor.is_over(layout.bounds()), || {
            delay(desktop_mode(), anchor)
        });
        if state.is_same_press(event) {
            shell.capture_event();
            return;
        }
        if let Some(press) = state.press.as_ref() {
            shell.request_redraw_at(press.due);
        }

        let lost = Event::Touch(touch::Event::FingerLost {
            id: touch::Finger(0),
            position: Point::ORIGIN,
        });
        if long {
            shell.publish(self.message.clone());
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            if long { &lost } else { event },
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message: Clone + 'a> From<LongPress<'a, Message>> for Element<'a, Message> {
    fn from(long_press: LongPress<'a, Message>) -> Self {
        Element::new(long_press)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(state: &mut State) -> Instant {
        let event = Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::ORIGIN,
        });
        assert!(!state.update(&event, true, || LONG_PRESS));
        state.press.as_ref().unwrap().due
    }

    fn redraw(at: Instant) -> Event {
        Event::Window(window::Event::RedrawRequested(at))
    }

    #[test]
    fn only_the_tablet_top_panel_waits_briefly() {
        assert_eq!(delay(false, PanelAnchor::Top), HELD_LONG_PRESS);
        assert_eq!(delay(false, PanelAnchor::Bottom), LONG_PRESS);
        assert_eq!(delay(true, PanelAnchor::Top), LONG_PRESS);
    }

    #[test]
    fn a_resting_finger_is_a_long_press_once() {
        let mut state = State::default();
        let due = press(&mut state);
        assert!(!state.update(&redraw(due - Duration::from_millis(1)), true, || LONG_PRESS));
        assert!(state.update(&redraw(due), true, || LONG_PRESS));
        assert!(!state.update(&redraw(due), true, || LONG_PRESS));
    }

    #[test]
    fn the_right_click_of_the_same_press_is_dropped() {
        let right = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right));
        let mut state = State::default();
        // One of a mouse, or of a finger whose long press was not seen here
        assert!(!state.is_same_press(&right));
        let due = press(&mut state);
        assert!(!state.is_same_press(&right));
        assert!(state.update(&redraw(due), true, || LONG_PRESS));
        assert!(state.is_same_press(&right));
        let lifted = Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: Point::ORIGIN,
        });
        assert!(!state.update(&lifted, true, || LONG_PRESS));
        assert!(!state.is_same_press(&right));
    }

    #[test]
    fn moving_or_lifting_ends_the_press() {
        let moved = Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: Point::new(SLOP + 1.0, 0.0),
        });
        let lifted = Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: Point::ORIGIN,
        });
        for end in [moved, lifted] {
            let mut state = State::default();
            let due = press(&mut state);
            assert!(!state.update(&end, true, || LONG_PRESS));
            assert!(!state.update(&redraw(due), true, || LONG_PRESS));
        }
    }
}
