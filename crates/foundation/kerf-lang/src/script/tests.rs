use super::*;
use crate::doc::parse_document;

const BASE: &str = r#"kerf 1
project name="t"

media m1 path="a.mov" rate=24 dur=00:10:00:00 video=1920x1080 audio=2ch@48000

sequence s1 name="Main" rate=24 size=1920x1080 audio=48000 start=01:00:00:00
  track V1 video
    clip c1 media=m1 src=00:00:10:00 at=01:00:00:00 dur=00:00:04:00 link=L1
    clip c2 media=m1 src=00:01:00:00 at=01:00:04:00 dur=00:00:03:00 link=L2
  track A1 audio
    clip a1 media=m1 src=00:00:10:00 at=01:00:00:00 dur=00:00:04:00 link=L1
    clip a2 media=m1 src=00:01:00:00 at=01:00:04:00 dur=00:00:03:00 link=L2
"#;

fn base() -> Project {
    parse_document(BASE, Catalog::builtin()).unwrap().project
}

fn run(project: &Project, script: &str) -> Applied {
    apply_script(project, Catalog::builtin(), script).unwrap_or_else(|errors| panic!("{errors:#?}"))
}

fn fails(project: &Project, script: &str) -> Diagnostic {
    apply_script(project, Catalog::builtin(), script)
        .expect_err("expected the script to fail")
        .remove(0)
}

#[test]
fn errors_name_the_failing_line_and_change_nothing() {
    let project = base();
    let error = fails(&project, "set c1 opacity=0.5\n\nroll c2 +6f\n");
    assert_eq!((error.code, error.span.unwrap().line), ("roll.no_cut", 3));
    assert_eq!(project, base());

    let error = fails(&project, "zoom c1");
    assert!(error.message.contains("unknown command `zoom`"));
    let error = fails(&project, "trim c1 sideways -1f");
    assert_eq!(error.span.unwrap().column, 9);
}

#[test]
fn printed_operations_replay_to_the_same_project() {
    let project = base();
    let applied = run(
        &project,
        r#"
insert media=m1 src=00:02:00:00 dur=36f at=01:00:02:00 on=V1,A1 as=c3,a3 opacity=0.8 name="cutaway"
slip c3 +6f
split c2 at=01:00:08:00 as=c2b
fx c3 add color.basic saturation=1.2
set c3 scale={0f:1 24f:1.2:ease} reset=opacity
transition add from=c1 to=c3 fx=dip dur=6f align=start color=#ffffff
marker add at=01:00:01:00 dur=12f name="note" note="check \"sync\""
extract from=01:00:09:00 to=01:00:09:12
track add V2 video before=V1 name="Overlay"
overwrite gen=title text="Day One" dur=48f at=01:00:00:00 on=V2 y=0.3
"#,
    );
    let printed = print_ops(&project, Catalog::builtin(), &applied.ops);
    let replayed = run(&project, &printed);
    assert_eq!(replayed.project, applied.project, "{printed}");
    assert!(!printed.contains("use "), "{printed}");
}

#[test]
fn macros_lower_loops_grid_and_pills_into_canonical_ops() {
    let doc = r#"kerf 1
project name="macros"
sequence s1 name="Main" rate=24 size=1280x720 audio=48000
  track V1 video
  track V2 video
  track V3 video
  track V4 video
"#;
    let project = parse_document(doc, Catalog::builtin()).unwrap().project;
    let script = r#"
let step = 24f
grid rows=2 cols=2 at=0f dur=96f on=V1,V2,V3,V4 gap=0.02 prefix=quad gen=shape@1
for (i, col) in [#ff5080, #50a0ff, #60d080, #f0c040]
  set quad_${i} fill=${col}
end
track add V5 video name="PillBG"
track add V6 video name="PillTxt"
pills on=V5,V6 prefix=sub y=0.38 bg=#161624 color=#ffffff size=0.042
  0f..24f "First caption"
  24f..48f "Second caption"
  48f..72f "Third caption"
end
"#;
    let applied = run(&project, script);
    // 4 grid clips + 4 color sets + 2 named tracks (AddTrack+SetTrack each) + 3*2 pill clips = 18 ops.
    assert_eq!(applied.ops.len(), 18);
    for i in 0..4 {
        assert!(applied.project.clip(&format!("quad_{i}")).is_some());
    }
    for i in 0..3 {
        assert!(applied.project.clip(&format!("sub_{i}_bg")).is_some());
        assert!(applied.project.clip(&format!("sub_{i}_txt")).is_some());
    }
    // Canonical printed document is pure flat `.kerf` that round-trips cleanly.
    let printed = crate::doc::print_document(
        &applied.project,
        Catalog::builtin(),
        crate::doc::PrintOptions::default(),
    );
    let reparsed = parse_document(&printed, Catalog::builtin())
        .unwrap()
        .project;
    assert_eq!(reparsed, applied.project);
}

#[test]
fn lens_upsert_reconciles_pills_lighting_and_scene_idempotently() {
    let doc = "kerf 1\nproject name=\"lens\"\nsequence main rate=24 size=1280x720 audio=48000\n  track V1 video\n";
    let p0 = parse_document(doc, Catalog::builtin()).unwrap().project;

    // 1. Single-line `scene` macro creates sequence, bg, 3D mesh, Toric camera + 3-point studio lighting.
    let p1 = run(
        &p0,
        r#"
scene id=s_hero rate=24 size=1280x720 dur=48f bg_kind=dots bg=#ffe4f0 bg2=#ff7eb8 cell=0.16 mesh="media/monika.glb" height=1.64 framing=full avoid=bottom lighting=studio cel=3 ink=0.006
use main
pills on=V2,V3 prefix=sub y=0.38 bg=#161624 color=#ffffff size=0.048
  0f..24f "First line"
  24f..48f "Second line"
  48f..72f "Third line"
end
"#,
    )
    .project;
    assert!(p1.sequence("s_hero").is_some());
    assert!(p1.clip("s_hero_mesh").is_some());
    assert!(p1.clip("s_hero_cam").is_some());
    assert!(p1.clip("s_hero_lgt_key").is_some());
    assert!(p1.clip("sub_2_txt").is_some());

    // 2. Simulate a human GUI edit adding an effect on `sub_1_txt`, then re-run `pills` with updated
    //    style/text + `prune=true` and switch `lighting` to `neon` in place!
    let p2 = run(
        &p1,
        "use main\nfx sub_1_txt add color.basic exposure=0.25\n",
    )
    .project;
    let p3 = run(
        &p2,
        r#"
use s_hero
lighting at=0f dur=48f preset=neon prefix=s_hero_lgt on=L1,L2,L3
use main
pills on=V2,V3 prefix=sub y=0.34 bg=#201830 color=#ffe066 size=0.052 prune=true
  0f..24f "Updated first line"
  24f..48f "Updated second line"
end
"#,
    )
    .project;
    // Human-added effect on `sub_1_txt` survives in-place Lens reconciliation!
    let sub1 = p3.clip("sub_1_txt").expect("sub_1_txt kept its ID");
    assert_eq!(
        sub1.effects.len(),
        1,
        "human-added effect must be preserved"
    );
    assert!(
        p3.clip("sub_2_txt").is_none(),
        "prune=true removes trailing row"
    );
    // Re-running `pills` after retiring `sub_0_bg` automatically advances generation without `id.retired`.
    let p4 = run(&p3, "use main\ndelete sub_0_bg sub_0_txt\n").project;
    let p5 = run(
        &p4,
        "use main\npills on=V2,V3 prefix=sub y=0.38\n  0f..24f \"Fresh gen\"\nend\n",
    )
    .project;
    assert!(p5.clip("sub_g2_0_txt").is_some());
}
