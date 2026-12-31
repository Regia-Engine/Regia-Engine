include!("support.rs");
use regia_macros::NetMessage;
#[derive(Clone, NetMessage)]
#[net(direction = "to_server")]
enum Misplaced {
    #[net(rate = "1/60")]
    Fire { power: u8 },
}
