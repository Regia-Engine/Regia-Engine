include!("support.rs");
use regia_macros::NetMessage;
#[derive(Clone, NetMessage)]
#[net(direction = "to_server")]
struct Misplaced {
    #[net(deliver_while_paused)]
    text: u8,
}
