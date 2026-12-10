//! The generation file as Settings ▸ Generation changes it: what the person wrote there that is
//! not changed stays as they wrote it; and a server it sets up, as Check Connection asks it.

use kerf_generate::settings::{ProviderSettings, Settings};

#[test]
fn a_server_set_up_or_taken_away_leaves_the_rest_of_the_file_as_it_was() {
    let written = r#"{
  "providers": {
    "previs": { "run": ["vork", "render", "{ref}", "--out", "{out}"], "takes": { "reads": ["ref"] } }
  },
  "note": "mine"
}"#;
    let mut settings = Settings::parse(written).unwrap();
    settings
        .set_endpoint("pod", " https://a.trycloudflare.com/ ")
        .unwrap();
    let read = Settings::parse(&settings.text()).unwrap();
    let providers: Vec<(&str, &ProviderSettings)> = read.providers().collect();
    assert_eq!(providers.len(), 2);
    assert!(matches!(
        providers.iter().find(|(name, _)| *name == "pod").unwrap().1,
        ProviderSettings::Endpoint { url } if url == "https://a.trycloudflare.com"
    ));
    assert!(matches!(
        providers.iter().find(|(name, _)| *name == "previs").unwrap().1,
        ProviderSettings::Command { run, takes: Some(_) } if run[0] == "vork"
    ));
    assert!(settings.text().contains("\"note\": \"mine\""));

    // Set again, it is changed where it is; taken away, the program stays.
    settings
        .set_endpoint("pod", "http://127.0.0.1:8190")
        .unwrap();
    settings.remove("pod");
    let read = Settings::parse(&settings.text()).unwrap();
    assert_eq!(
        read.providers().map(|(name, _)| name).collect::<Vec<_>>(),
        ["previs"]
    );

    // What cannot be a provider is refused, and leaves it as it was.
    let before = settings.text();
    for (name, url) in [
        ("a/b", "https://x.dev"),
        ("pod", "ftp://x.dev"),
        ("pod", "x.dev"),
    ] {
        assert!(settings.set_endpoint(name, url).is_err(), "{name} {url}");
    }
    assert_eq!(settings.text(), before);
}

/// A server's address changed in Settings ▸ Generation keeps what else the file says of it: a
/// Posterior v2 server stays one. A program made a server is a server alone.
#[test]
fn a_server_given_a_new_address_keeps_what_else_it_says() {
    use kerf_generate::settings::Protocol;
    let mut settings = Settings::parse(
        r#"{"providers": {
            "live": {"url": "http://127.0.0.1:8391", "protocol": "posterior-v2", "note": "mine"},
            "previs": {"run": ["vork", "{out}"]}
        }}"#,
    )
    .unwrap();
    settings
        .set_endpoint("live", "https://render.example")
        .unwrap();
    settings
        .set_endpoint("previs", "https://previs.example")
        .unwrap();
    let read = Settings::parse(&settings.text()).unwrap();
    assert_eq!(read.protocol("live"), Protocol::PosteriorV2);
    assert_eq!(
        read.posterior_providers().collect::<Vec<_>>(),
        [("live", "https://render.example")]
    );
    assert!(settings.text().contains("\"note\": \"mine\""));
    assert!(matches!(
        read.providers().find(|(name, _)| *name == "previs").unwrap().1,
        ProviderSettings::Endpoint { url } if url == "https://previs.example"
    ));
}

/// A server is made a render model's and a generation server again, keeping what else it says;
/// a program is neither.
#[test]
fn a_server_is_said_to_be_a_render_model_s_and_then_not() {
    use kerf_generate::settings::Protocol;
    let mut settings = Settings::parse(
        r#"{"providers": {
            "live": {"url": "http://127.0.0.1:8391", "note": "mine"},
            "previs": {"run": ["vork", "{out}"]}
        }}"#,
    )
    .unwrap();
    settings
        .set_protocol("live", Protocol::PosteriorV2)
        .unwrap();
    let read = Settings::parse(&settings.text()).unwrap();
    assert_eq!(
        read.posterior_providers().collect::<Vec<_>>(),
        [("live", "http://127.0.0.1:8391")]
    );
    assert!(settings.text().contains("\"note\": \"mine\""));
    settings.set_protocol("live", Protocol::Generation).unwrap();
    let read = Settings::parse(&settings.text()).unwrap();
    assert_eq!(read.protocol("live"), Protocol::Generation);
    assert_eq!(read.posterior_providers().count(), 0);
    assert!(!settings.text().contains("protocol"));
    assert!(settings.text().contains("\"note\": \"mine\""));
    for name in ["previs", "nobody"] {
        assert!(
            settings.set_protocol(name, Protocol::PosteriorV2).is_err(),
            "{name}"
        );
    }
    assert_eq!(settings.text(), read.text());
}

#[test]
fn a_provider_that_is_neither_a_server_nor_a_program_is_refused_by_its_name() {
    for (written, why) in [
        (r#"{"providers": {"pod": {}}}"#, "neither a `url`"),
        (
            r#"{"providers": {"pod": {"url": "https://x.dev", "run": ["a", "{out}"]}}}"#,
            "both a `url` and a `run`",
        ),
        (
            r#"{"providers": {"cli": {"run": ["a", "b"]}}}"#,
            "names neither `{request}` nor `{out}`",
        ),
        (
            r#"{"providers": {"cli": {"run": ["a", "{out}"], "takes": {"rate": 0}}}}"#,
            "`rate` in `takes`",
        ),
        // A program set up by hand that says it reads what no line hands a model is a slip
        // said now, where a server's model saying so is one a later Kerf hands.
        (
            r#"{"providers": {"cli": {"run": ["a", "{out}"], "takes": {"reads": ["guide", "gude_depth"]}}}}"#,
            "names `gude_depth`",
        ),
        (r#"{"providers": ["pod"]}"#, "`providers` is not an object"),
    ] {
        let refused = Settings::parse(written).unwrap_err();
        assert!(refused.contains(why), "{written}: {refused}");
    }
}

/// A server is asked which version of the API it speaks before its models are read: one that
/// speaks another is refused by its version, where its models might read as something else,
/// and one from before it was asked (404) is read as it always was.
#[test]
fn a_server_that_speaks_another_version_of_the_api_is_refused_by_its_version() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let serve = |info: Option<&'static str>| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                let mut asked = String::new();
                BufReader::new(&stream).read_line(&mut asked).unwrap();
                let (status, body) = match asked.split_whitespace().nth(1) {
                    Some("/v1") => match info {
                        Some(info) => ("200 OK", info),
                        None => ("404 Not Found", r#"{"error": "no such path"}"#),
                    },
                    _ => (
                        "200 OK",
                        r#"{"models": [{"name": "shot", "reads": ["guide"]}]}"#,
                    ),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    };

    for info in [None, Some(r#"{"api": 1, "serves": ["preview"]}"#)] {
        let listed = kerf_generate::ask_models(&serve(info), Some("key")).unwrap();
        assert_eq!(listed[0].name, "shot", "{info:?}");
    }
    let refused =
        kerf_generate::ask_models(&serve(Some(r#"{"api": 2}"#)), Some("key")).unwrap_err();
    assert!(
        refused.contains("version 2 of the Kerf generation API")
            && refused.contains("speaks version 1"),
        "{refused}"
    );
}
