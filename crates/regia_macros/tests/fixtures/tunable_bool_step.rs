include!("support.rs");
use regia_macros::Tunable;
#[derive(Tunable)]
#[tune(group = "GUN")]
struct Dials {
    #[tune(step = 1.0)]
    dial: bool,
}
