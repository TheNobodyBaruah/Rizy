//! Fails the build, with an explanation, if this crate breaks the layering rules.

fn main() {
    harness_layering::enforce();
}
