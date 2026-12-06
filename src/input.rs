use ironrdp::input::{Database, MouseButton, Operation, Scancode, WheelRotations};
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta};
use winit::keyboard::{KeyCode, PhysicalKey};

/// Translates `winit` keyboard and mouse events into IronRDP `FastPathInputEvent`s.
pub struct InputTranslator {
    database: Database,
}

impl Default for InputTranslator {
    fn default() -> Self {
        Self {
            database: Database::new(),
        }
    }
}

impl InputTranslator {
    /// Translates cursor movement into FastPath mouse events.
    pub fn on_cursor_moved(&mut self, x: u16, y: u16) -> Vec<FastPathInputEvent> {
        self.apply_ops([Operation::MouseMove(ironrdp::input::MousePosition { x, y })])
    }

    /// Translates mouse button press/release into FastPath mouse events.
    pub fn on_mouse_button(
        &mut self,
        button: WinitMouseButton,
        state: ElementState,
    ) -> Vec<FastPathInputEvent> {
        let Some(rdp_button) = map_mouse_button(button) else {
            return Vec::new();
        };
        let op = match state {
            ElementState::Pressed => Operation::MouseButtonPressed(rdp_button),
            ElementState::Released => Operation::MouseButtonReleased(rdp_button),
        };
        self.apply_ops([op])
    }

    /// Translates mouse wheel scroll deltas into FastPath wheel events.
    pub fn on_mouse_wheel(&mut self, delta: MouseScrollDelta) -> Vec<FastPathInputEvent> {
        let (is_vertical, amount) = match delta {
            MouseScrollDelta::LineDelta(x, y) => {
                if y.abs() >= x.abs() {
                    (true, (y * 120.0).round() as i16)
                } else {
                    (false, (x * 120.0).round() as i16)
                }
            }
            MouseScrollDelta::PixelDelta(pos) => {
                if pos.y.abs() >= pos.x.abs() {
                    (true, pos.y.round().clamp(-32768.0, 32767.0) as i16)
                } else {
                    (false, pos.x.round().clamp(-32768.0, 32767.0) as i16)
                }
            }
        };

        if amount == 0 {
            return Vec::new();
        }

        self.apply_ops([Operation::WheelRotations(WheelRotations {
            is_vertical,
            rotation_units: amount,
        })])
    }

    /// Translates physical keyboard key events into XT scancodes.
    pub fn on_keyboard_input(
        &mut self,
        physical_key: PhysicalKey,
        state: ElementState,
    ) -> Vec<FastPathInputEvent> {
        let PhysicalKey::Code(code) = physical_key else {
            return Vec::new();
        };
        let Some(scancode) = map_keycode_to_scancode(code) else {
            return Vec::new();
        };

        let op = match state {
            ElementState::Pressed => Operation::KeyPressed(scancode),
            ElementState::Released => Operation::KeyReleased(scancode),
        };
        self.apply_ops([op])
    }

    fn apply_ops(&mut self, ops: impl IntoIterator<Item = Operation>) -> Vec<FastPathInputEvent> {
        self.database.apply(ops).into_vec()
    }
}

fn map_mouse_button(button: WinitMouseButton) -> Option<MouseButton> {
    match button {
        WinitMouseButton::Left => Some(MouseButton::Left),
        WinitMouseButton::Right => Some(MouseButton::Right),
        WinitMouseButton::Middle => Some(MouseButton::Middle),
        WinitMouseButton::Back => Some(MouseButton::X1),
        WinitMouseButton::Forward => Some(MouseButton::X2),
        WinitMouseButton::Other(_) => None,
    }
}

/// Maps `winit::keyboard::KeyCode` to XT Set-1 scancodes (`Scancode::from_u8(extended, code)`).
fn map_keycode_to_scancode(code: KeyCode) -> Option<Scancode> {
    let (extended, sc) = match code {
        KeyCode::Escape => (false, 0x01),
        KeyCode::Digit1 => (false, 0x02),
        KeyCode::Digit2 => (false, 0x03),
        KeyCode::Digit3 => (false, 0x04),
        KeyCode::Digit4 => (false, 0x05),
        KeyCode::Digit5 => (false, 0x06),
        KeyCode::Digit6 => (false, 0x07),
        KeyCode::Digit7 => (false, 0x08),
        KeyCode::Digit8 => (false, 0x09),
        KeyCode::Digit9 => (false, 0x0A),
        KeyCode::Digit0 => (false, 0x0B),
        KeyCode::Minus => (false, 0x0C),
        KeyCode::Equal => (false, 0x0D),
        KeyCode::Backspace => (false, 0x0E),
        KeyCode::Tab => (false, 0x0F),
        KeyCode::KeyQ => (false, 0x10),
        KeyCode::KeyW => (false, 0x11),
        KeyCode::KeyE => (false, 0x12),
        KeyCode::KeyR => (false, 0x13),
        KeyCode::KeyT => (false, 0x14),
        KeyCode::KeyY => (false, 0x15),
        KeyCode::KeyU => (false, 0x16),
        KeyCode::KeyI => (false, 0x17),
        KeyCode::KeyO => (false, 0x18),
        KeyCode::KeyP => (false, 0x19),
        KeyCode::BracketLeft => (false, 0x1A),
        KeyCode::BracketRight => (false, 0x1B),
        KeyCode::Enter => (false, 0x1C),
        KeyCode::ControlLeft => (false, 0x1D),
        KeyCode::KeyA => (false, 0x1E),
        KeyCode::KeyS => (false, 0x1F),
        KeyCode::KeyD => (false, 0x20),
        KeyCode::KeyF => (false, 0x21),
        KeyCode::KeyG => (false, 0x22),
        KeyCode::KeyH => (false, 0x23),
        KeyCode::KeyJ => (false, 0x24),
        KeyCode::KeyK => (false, 0x25),
        KeyCode::KeyL => (false, 0x26),
        KeyCode::Semicolon => (false, 0x27),
        KeyCode::Quote => (false, 0x28),
        KeyCode::Backquote => (false, 0x29),
        KeyCode::ShiftLeft => (false, 0x2A),
        KeyCode::Backslash => (false, 0x2B),
        KeyCode::KeyZ => (false, 0x2C),
        KeyCode::KeyX => (false, 0x2D),
        KeyCode::KeyC => (false, 0x2E),
        KeyCode::KeyV => (false, 0x2F),
        KeyCode::KeyB => (false, 0x30),
        KeyCode::KeyN => (false, 0x31),
        KeyCode::KeyM => (false, 0x32),
        KeyCode::Comma => (false, 0x33),
        KeyCode::Period => (false, 0x34),
        KeyCode::Slash => (false, 0x35),
        KeyCode::ShiftRight => (false, 0x36),
        KeyCode::NumpadMultiply => (false, 0x37),
        KeyCode::AltLeft => (false, 0x38),
        KeyCode::Space => (false, 0x39),
        KeyCode::CapsLock => (false, 0x3A),
        KeyCode::F1 => (false, 0x3B),
        KeyCode::F2 => (false, 0x3C),
        KeyCode::F3 => (false, 0x3D),
        KeyCode::F4 => (false, 0x3E),
        KeyCode::F5 => (false, 0x3F),
        KeyCode::F6 => (false, 0x40),
        KeyCode::F7 => (false, 0x41),
        KeyCode::F8 => (false, 0x42),
        KeyCode::F9 => (false, 0x43),
        KeyCode::F10 => (false, 0x44),
        KeyCode::NumLock => (false, 0x45),
        KeyCode::ScrollLock => (false, 0x46),
        KeyCode::Numpad7 => (false, 0x47),
        KeyCode::Numpad8 => (false, 0x48),
        KeyCode::Numpad9 => (false, 0x49),
        KeyCode::NumpadSubtract => (false, 0x4A),
        KeyCode::Numpad4 => (false, 0x4B),
        KeyCode::Numpad5 => (false, 0x4C),
        KeyCode::Numpad6 => (false, 0x4D),
        KeyCode::NumpadAdd => (false, 0x4E),
        KeyCode::Numpad1 => (false, 0x4F),
        KeyCode::Numpad2 => (false, 0x50),
        KeyCode::Numpad3 => (false, 0x51),
        KeyCode::Numpad0 => (false, 0x52),
        KeyCode::NumpadDecimal => (false, 0x53),
        KeyCode::F11 => (false, 0x57),
        KeyCode::F12 => (false, 0x58),
        KeyCode::NumpadEnter => (true, 0x1C),
        KeyCode::ControlRight => (true, 0x1D),
        KeyCode::NumpadDivide => (true, 0x35),
        KeyCode::PrintScreen => (true, 0x37),
        KeyCode::AltRight => (true, 0x38),
        KeyCode::Home => (true, 0x47),
        KeyCode::ArrowUp => (true, 0x48),
        KeyCode::PageUp => (true, 0x49),
        KeyCode::ArrowLeft => (true, 0x4B),
        KeyCode::ArrowRight => (true, 0x4D),
        KeyCode::End => (true, 0x4F),
        KeyCode::ArrowDown => (true, 0x50),
        KeyCode::PageDown => (true, 0x51),
        KeyCode::Insert => (true, 0x52),
        KeyCode::Delete => (true, 0x53),
        KeyCode::SuperLeft => (true, 0x5B),
        KeyCode::SuperRight => (true, 0x5C),
        KeyCode::ContextMenu => (true, 0x5D),
        _ => return None,
    };

    Some(Scancode::from_u8(extended, sc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_mouse_and_keyboard_events() {
        let mut translator = InputTranslator::default();

        let move_events = translator.on_cursor_moved(100, 200);
        assert_eq!(move_events.len(), 1);

        let click_events =
            translator.on_mouse_button(WinitMouseButton::Left, ElementState::Pressed);
        assert_eq!(click_events.len(), 1);

        let key_events = translator
            .on_keyboard_input(PhysicalKey::Code(KeyCode::KeyA), ElementState::Pressed);
        assert_eq!(key_events.len(), 1);
    }
}
