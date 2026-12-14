#[path = "support/sequence_inputs.rs"]
mod inputs;

#[test]
fn transform_constraint_axis_changes_dirty_the_take() {
    inputs::isolated(|| inputs::constraint(1.3));
}

#[test]
fn range_drivers_cannot_observe_sparse_repair_bounds() {
    inputs::isolated(|| inputs::driver(1.2));
}

#[test]
fn external_ply_changes_match_a_fresh_render() {
    inputs::isolated(|| inputs::geometry(1.0));
}
