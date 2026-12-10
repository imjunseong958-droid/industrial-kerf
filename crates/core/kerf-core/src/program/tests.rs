use super::*;
use kerf_lang::parse_document;

fn project(body: &str) -> Project {
    let text = format!(
        "kerf 1\nproject name=\"t\"\n\
         media m1 path=\"/media/a.mov\" rate=24 dur=00:01:00:00 video=1920x1080 audio=2ch@48000\n\
         media m2 path=\"/media/b.mov\" rate=24 dur=00:01:00:00 video=1280x720 audio=2ch@48000\n\
         {body}"
    );
    parse_document(&text, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("{errors:?}"))
        .project
}

fn compile(project: &Project) -> CompiledProgram {
    compile_program(project, Catalog::builtin(), &ProgramOptions::default()).expect("compiles")
}

#[test]
fn seconds_and_samples_are_exact() {
    let ntsc = Rate::FPS_23_976;
    assert_eq!(secs(ntsc.time_of(1)), "0.041708333");
    assert_eq!(secs(ntsc.time_of(24_000)), "1001");
    assert_eq!(secs(Time::ZERO), "0");
    assert_eq!(secs(-Rate::FPS_24.time_of(12)), "-0.5");
    assert_eq!(samples(ntsc.time_of(1)), 2002);
    assert_eq!(samples(Rate::FPS_24.time_of(24)), 48_000);
}

#[test]
fn crossfades_use_handles_and_fade_both_sides() {
    let project = project(
        "sequence s1 rate=24 size=1920x1080 audio=48000\n\
         \x20 track V1 video\n\
         \x20   clip c1 media=m1 src=00:00:02:00 at=0f dur=48f\n\
         \x20   clip c2 media=m2 src=00:00:02:00 at=48f dur=48f\n\
         \x20   transition t1 from=c1 to=c2 fx=kernel.transition dur=12f\n\
         \x20 track A1 audio\n\
         \x20   clip a1 media=m1 src=00:00:02:00 at=0f dur=48f\n\
         \x20   clip a2 media=m2 src=00:00:02:00 at=48f dur=48f\n\
         \x20   transition t2 from=a1 to=a2 fx=crossfade dur=12f\n",
    );
    let compiled = compile(&project);
    let argv = compiled.argv.join(" ");
    // The outgoing clip plays 6 frames past the cut, the incoming one 6
    // frames before it.
    assert!(argv.contains("-ss 2 -t 2.25 -i /media/a.mov"), "{argv}");
    assert!(argv.contains("-ss 1.75 -t 2.25 -i /media/b.mov"), "{argv}");
    let graph = &compiled.filter_complex;
    assert!(
        graph.contains("afade=t=out:st=1.75:d=0.5:curve=qsin"),
        "{graph}"
    );
    assert!(
        graph.contains("afade=t=in:st=0:d=0.5:curve=qsin"),
        "{graph}"
    );
    // The incoming clip starts 84000 samples in, while the outgoing one still sounds: each is a
    // stream of its own, as long as the program, and the two are summed.
    assert!(
        graph.contains("anullsrc=r=48000:cl=stereo,atrim=end_sample=84000[gap4]"),
        "{graph}"
    );
    assert!(
        graph.contains("[sound1]apad=whole_len=192000,atrim=end_sample=192000[piece3]"),
        "{graph}"
    );
    assert!(
        graph.contains("[sound2]apad=whole_len=108000,atrim=end_sample=108000[piece5]"),
        "{graph}"
    );
    assert!(
        graph.contains("[gap4][piece5]concat=n=2:v=0:a=1[lane6]"),
        "{graph}"
    );
    assert!(
        graph.contains("[bed0][piece3][lane6]amix=inputs=3"),
        "{graph}"
    );
}
