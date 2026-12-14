#[path = "support/sequence_inputs.rs"]
mod inputs;

#[test]
fn installing_a_build_dirties_identical_scene_inputs() {
    inputs::isolated(inputs::build_change);
}

#[test]
fn transform_constraint_axis_changes_dirty_the_take() {
    inputs::isolated(|eng| inputs::constraint(eng, 1.3));
}

#[test]
fn range_drivers_cannot_observe_sparse_repair_bounds() {
    inputs::isolated(|eng| inputs::driver(eng, 1.2));
}

#[test]
fn view_layer_attributes_cannot_observe_sparse_repair_bounds() {
    inputs::isolated(|eng| inputs::attribute(eng, 3));
}

#[test]
fn external_ply_changes_match_a_fresh_render() {
    inputs::isolated(|eng| inputs::geometry(eng, 1.0));
}
