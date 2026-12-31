include!("support.rs");
use regia_macros::NetMessage;
#[derive(Clone, NetMessage)]
#[net(direction = "to_server", version = 2u8)]
struct Suffix {
    field: u8,
}
