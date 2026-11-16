use neuro_log_attribution_macro_support::FixtureAttributable;

fn main() {
    let _span = neuro_log::attribution_span!(&FixtureAttributable);
}
