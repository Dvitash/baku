//! ba search: exact names first, ranked words otherwise, nearest names when nothing matches.

use ba_spec::SpecRegistry;
use ba_spec::search::{nearest, search};

fn names(query: &str) -> Vec<String> {
    let registry = SpecRegistry::load_all();
    search(&registry, query)
        .iter()
        .map(|spec| spec.name.clone())
        .collect()
}

#[test]
fn an_exact_name_is_the_one_hit() {
    assert_eq!(names("camera.fit"), ["camera.fit"]);
    assert_eq!(names("render_frame"), ["render.frame"]);
    assert_eq!(names("tools.ba.scene_inspect"), ["scene.inspect"]);
}

#[test]
fn words_rank_the_closest_commands_first() {
    assert_eq!(names("fit")[0], "camera.fit");
    assert_eq!(names("contact sheet")[0], "render.contact_sheet");
    assert_eq!(names("scene validate")[0], "scene.validate");
    assert_eq!(names("vertex weights")[0], "mesh.vertex_groups");
    // Words are OR-ed: one unknown word doesn't hide the match.
    assert_eq!(names("keyframe zzzz")[0], "anim.keyframe");
    // Prefixes of four letters or more match (plural, stem).
    assert!(names("sequences").contains(&"render.sequence".to_string()));
    assert!(names("render").len() <= ba_spec::search::MAX_HITS);
}

#[test]
fn no_match_names_the_nearest_commands() {
    assert!(names("gore spurt").is_empty());
    let registry = SpecRegistry::load_all();
    let close = nearest(&registry, "snapshott restor");
    assert!(close.contains(&"snapshot.restore".to_string()), "{close:?}");
    assert!(!nearest(&registry, "gore spurt").is_empty());
}
