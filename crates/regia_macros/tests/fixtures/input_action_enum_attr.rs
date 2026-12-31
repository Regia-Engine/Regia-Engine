include!("support.rs");
use regia_macros::InputAction;
#[derive(Clone, Copy, InputAction)]
#[action(kind = Axis2D)]
enum Stick {
    Left,
}
