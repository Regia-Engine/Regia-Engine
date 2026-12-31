include!("support.rs");
use regia_macros::Tunable;
#[derive(Tunable)]
#[tune(group = "GUN")]
struct Dials {
    #[tune(label = "a", max = 1.0)]
    dial: bool,
}
