use serde_json::json;

use super::*;

fn state() -> State {
    State {
        component: vec![0, 1, 254, 255],
        controller: Vec::new(),
    }
}

#[test]
fn a_state_survives_the_collection_and_anything_else_is_an_empty_one() {
    let setting = state().to_setting();
    assert_eq!(setting, "0001feff.");
    assert_eq!(State::from_setting(Some(&json!(setting))), state());
    for broken in [
        json!("0001fe"),
        json!("abc."),
        json!("zz."),
        json!("é."),
        json!(7),
    ] {
        assert_eq!(
            State::from_setting(Some(&broken)),
            State::default(),
            "{broken}"
        );
    }
    assert_eq!(State::from_setting(None), State::default());
}

#[test]
fn only_plugins_inside_the_user_s_folders_may_be_loaded() {
    let folders = [PathBuf::from("/Plugins/VST3")];
    let may = |path: &str| allowed(Path::new(path), &folders);
    assert!(may("/Plugins/VST3/EQ.vst3") && may("/Plugins/VST3/Vendor/EQ.VST3"));
    assert!(!may("/Plugins/VST3 of others/EQ.vst3"), "another folder");
    assert!(!may("/Plugins/VST3/../EQ.vst3"), "a way out");
    assert!(!may("/Plugins/VST3/EQ.dylib"), "no VST3");
    assert!(!may("") && !may("EQ.vst3"));
}

#[test]
fn frames_come_out_as_they_went_in_and_broken_ones_are_errors() {
    let mut samples = [0.0; BLOCK_SAMPLES];
    (samples[0], samples[BLOCK_SAMPLES - 1]) = (0.25, -1.0);
    let mut wire = Vec::new();
    FromHost::Block(Block { number: 7, samples })
        .write(&mut wire)
        .unwrap();
    FromHost::State(state()).write(&mut wire).unwrap();
    let (mut from, mut body) = (&wire[..], Vec::new());
    match FromHost::read(&mut from, &mut body).unwrap() {
        FromHost::Block(block) => assert!(block.number == 7 && block.samples == samples),
        _ => panic!("not the block"),
    }
    assert!(matches!(FromHost::read(&mut from, &mut body), Ok(FromHost::State(s)) if s == state()));
    assert!(FromHost::read(&mut from, &mut body).is_err(), "the end");
    // A length of 4 GB is refused before anything is allocated for it, as are an unknown tag and a
    // block of another size.
    for broken in [[2, 255, 255, 255, 255], [99, 0, 0, 0, 0], [2, 0, 0, 0, 0]] {
        assert!(FromHost::read(&mut &broken[..], &mut Vec::new()).is_err());
    }
}
