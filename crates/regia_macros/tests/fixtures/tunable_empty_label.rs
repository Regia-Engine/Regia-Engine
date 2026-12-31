include!("support.rs");
use regia_macros::Tunable;
#[derive(Tunable)]
#[tune(group = "GUN")]
struct Dials {
    #[tune(kind = "choice", labels = "a,,b")]
    dial: u32,
}
