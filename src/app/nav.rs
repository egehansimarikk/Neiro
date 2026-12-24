//! Where the user has been: the pages behind "back" and "forward", and the mouse buttons for them.

use std::mem;

use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};

/// The place on screen, and those before and after it.
#[derive(Debug, Default)]
pub(super) struct History<T> {
    here: T,
    /// The nearest is last, in both.
    back: Vec<T>,
    forward: Vec<T>,
}

impl<T: PartialEq> History<T> {
    /// Go somewhere new, which ends the way forward. Not when it is on screen already.
    pub fn visit(&mut self, place: T) {
        if place != self.here {
            self.back.push(mem::replace(&mut self.here, place));
            self.forward.clear();
        }
    }

    /// One step back; `None` at the start.
    pub fn back(&mut self) -> Option<&T> {
        let place = self.back.pop()?;
        self.forward.push(mem::replace(&mut self.here, place));
        Some(&self.here)
    }

    /// One step forward again; `None` at the end.
    pub fn forward(&mut self) -> Option<&T> {
        let place = self.forward.pop()?;
        self.back.push(mem::replace(&mut self.here, place));
        Some(&self.here)
    }

    /// Forget all other places before and after this one, but none that `keep` wants.
    pub fn retain(&mut self, keep: impl Fn(&T) -> bool) {
        for places in [&mut self.back, &mut self.forward] {
            places.retain(&keep);
            // What was between them is gone: no step may lead to where one already is.
            places.dedup();
            if places.last() == Some(&self.here) {
                places.pop();
            }
        }
    }
}

/// What a window event means for the side buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SideButton {
    Back,
    Forward,
    /// Let go of: nothing to do, but not for the page either, which never saw the press.
    Released,
}

/// `None` for everything that is not a side button.
pub(super) fn side_button(event: &WindowEvent) -> Option<SideButton> {
    let WindowEvent::MouseInput { state, button, .. } = event else {
        return None;
    };
    let pressed = match button {
        MouseButton::Back => SideButton::Back,
        MouseButton::Forward => SideButton::Forward,
        _ => return None,
    };
    Some(match state {
        ElementState::Pressed => pressed,
        ElementState::Released => SideButton::Released,
    })
}

#[cfg(test)]
mod tests {
    use slint::winit_030::winit::event::DeviceId;

    use super::*;

    /// Visits `places` in turn, from "home".
    fn visited(places: &[&'static str]) -> History<&'static str> {
        let mut history = History {
            here: "home",
            back: Vec::new(),
            forward: Vec::new(),
        };
        for place in places {
            history.visit(place);
        }
        history
    }

    #[test]
    fn goes_back_and_forward_through_the_visited_places() {
        let mut history = visited(&["library", "album", "artist"]);
        assert_eq!(history.back(), Some(&"album"));
        assert_eq!(history.back(), Some(&"library"));
        assert_eq!(history.forward(), Some(&"album"));
        assert_eq!(history.back(), Some(&"library"));
        assert_eq!(history.back(), Some(&"home"));
        assert_eq!(history.forward(), Some(&"library"));
        assert_eq!(history.forward(), Some(&"album"));
        assert_eq!(history.forward(), Some(&"artist"));
    }

    #[test]
    fn stays_put_at_either_end() {
        let mut history = visited(&[]);
        assert_eq!(history.back(), None);
        assert_eq!(history.forward(), None);
        history.visit("album");
        assert_eq!(history.forward(), None);
        assert_eq!(history.back(), Some(&"home"));
        // Pressing on at the start loses nothing of the way forward.
        assert_eq!(history.back(), None);
        assert_eq!(history.back(), None);
        assert_eq!(history.forward(), Some(&"album"));
    }

    #[test]
    fn a_new_place_ends_the_way_forward() {
        let mut history = visited(&["library", "album"]);
        history.back();
        history.visit("explore");
        assert_eq!(history.forward(), None);
        assert_eq!(history.back(), Some(&"library"));
        assert_eq!(history.back(), Some(&"home"));
    }

    #[test]
    fn the_place_on_screen_is_not_visited_again() {
        let mut history = visited(&["library", "album"]);
        history.back();
        // The page reports itself as shown after every change, also after going back.
        history.visit("library");
        assert_eq!(history.forward(), Some(&"album"));
        history.visit("album");
        assert_eq!(history.back(), Some(&"library"));
    }

    #[test]
    fn forgets_places_without_leaving_steps_that_go_nowhere() {
        let mut history = visited(&["mix", "home", "library", "album", "library", "song", "home"]);
        for _ in 0..3 {
            history.back();
        }
        // home, mix, home, library, [album], library, song, home
        history.retain(|place| ["home", "library"].contains(place));
        assert_eq!(history.back(), Some(&"library"));
        assert_eq!(history.back(), Some(&"home"));
        assert_eq!(history.back(), None);
        assert_eq!(history.forward(), Some(&"library"));
        // What is on screen stays until it is left.
        assert_eq!(history.forward(), Some(&"album"));
        assert_eq!(history.forward(), Some(&"library"));
        assert_eq!(history.forward(), Some(&"home"));
        assert_eq!(history.forward(), None);

        let mut history = visited(&["mix", "home"]);
        history.retain(|&place| place == "home");
        assert_eq!(history.back(), None);
    }

    #[test]
    fn tells_the_side_buttons_from_the_others() {
        let event = |state, button| WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state,
            button,
        };
        let pressed = |button| side_button(&event(ElementState::Pressed, button));
        let released = |button| side_button(&event(ElementState::Released, button));
        assert_eq!(pressed(MouseButton::Back), Some(SideButton::Back));
        assert_eq!(pressed(MouseButton::Forward), Some(SideButton::Forward));
        assert_eq!(released(MouseButton::Back), Some(SideButton::Released));
        assert_eq!(released(MouseButton::Forward), Some(SideButton::Released));
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Other(7),
        ] {
            assert_eq!(pressed(button), None);
            assert_eq!(released(button), None);
        }
        let left = WindowEvent::CursorLeft {
            device_id: DeviceId::dummy(),
        };
        assert_eq!(side_button(&left), None);
    }
}
