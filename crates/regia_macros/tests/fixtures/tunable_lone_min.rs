include!("support.rs");
use regia_macros::Tunable;
#[derive(Tunable)]
#[tune(group = "GUN")]
struct Dials {
    #[tune(label = "a", min = 0.0)]
    dial: f32,
}
