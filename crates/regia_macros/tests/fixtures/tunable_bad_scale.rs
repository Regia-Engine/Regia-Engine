include!("support.rs");
use regia_macros::Tunable;
#[derive(Tunable)]
#[tune(group = "GUN")]
struct Dials {
    #[tune(scale = "cubic")]
    dial: f32,
}
