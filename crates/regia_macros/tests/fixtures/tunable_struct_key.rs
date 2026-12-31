include!("support.rs");
use regia_macros::Tunable;
#[derive(Tunable)]
#[tune(group = "GUN", min = 0.0)]
struct Dials {
    #[tune(label = "a")]
    dial: f32,
}
