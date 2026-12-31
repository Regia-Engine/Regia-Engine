include!("support.rs");
use regia_macros::Tunable;
#[derive(Tunable)]
#[tune]
struct Bare {
    #[tune(group = "GUN")]
    enabled: bool,
}
