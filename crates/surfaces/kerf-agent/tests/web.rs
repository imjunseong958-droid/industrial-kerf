//! The web for Kerf's own agent: a search is the model service's own, a page is read as
//! its words, and no address but the public web's is read.

use kerf_agent::web::{add_web_tools_with, fetch, public, search, Page, PageFetcher, WebOptions};
use kerf_agent::{JsonHttpClient, ProviderError, ProviderName, ToolMap};
use proptest::prelude::*;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

/// Answers each request with the next of `said`, keeping what was asked.
struct Service {
    said: Mutex<Vec<Result<Value, String>>>,
    asked: Mutex<Vec<(String, Value)>>,
}

impl Service {
    fn saying(said: Vec<Result<Value, String>>) -> Self {
        Self {
            said: Mutex::new(said),
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl JsonHttpClient for Service {
    fn post_json(
        &self,
        url: &str,
        _: &[(String, String)],
        body: &Value,
    ) -> Result<Value, ProviderError> {
        self.asked
            .lock()
            .unwrap()
            .push((url.to_owned(), body.clone()));
        self.said
            .lock()
            .unwrap()
            .remove(0)
            .map_err(|message| ProviderError {
                code: "PROVIDER_HTTP_ERROR".into(),
                message,
            })
    }
}

struct OnePage(Page);

impl PageFetcher for OnePage {
    fn get(&self, _: &str) -> Result<Page, String> {
        Ok(self.0.clone())
    }
}

fn options(provider: ProviderName, base_url: Option<&str>, hosted: bool) -> WebOptions {
    WebOptions {
        provider,
        api_key: Some("key".into()),
        base_url: base_url.map(str::to_owned),
        model: None,
        hosted,
    }
}

fn tools(options: WebOptions) -> Vec<String> {
    let mut tools = ToolMap::new();
    add_web_tools_with(
        &mut tools,
        options,
        Arc::new(Service::saying(Vec::new())),
        Arc::new(OnePage(Page::default())),
    );
    tools.into_keys().collect()
}

#[test]
fn a_search_is_the_providers_own_and_only_its_own_service_is_asked_for_one() {
    // Anthropic: the answer's text and the pages its search found, once each. A model the
    // newest search is too new for is asked with the one before, and a search that paused
    // is gone on with.
    let service = Service::saying(vec![
        Err("400: tool type not supported".into()),
        Ok(json!({"stop_reason": "pause_turn", "content": [
            {"type": "server_tool_use", "id": "s1", "name": "web_search", "input": {"query": "q"}},
            {"type": "web_search_tool_result", "tool_use_id": "s1", "content": [
                {"type": "web_search_result", "url": "https://a.example/1", "title": "One"}]}]})),
        Ok(json!({"stop_reason": "end_turn", "content": [
            {"type": "web_search_tool_result", "tool_use_id": "s2", "content": [
                {"type": "web_search_result", "url": "https://a.example/1", "title": "One"},
                {"type": "web_search_result", "url": "https://b.example/2", "title": "Two"}]},
            {"type": "text", "text": "Version 3 came out in May."}]})),
    ]);
    let found = search(
        &service,
        &options(ProviderName::Anthropic, None, false),
        "latest version",
    )
    .expect("found");
    assert_eq!(found["answer"], "Version 3 came out in May.");
    assert_eq!(
        found["sources"],
        json!([{"title": "One", "url": "https://a.example/1"},
               {"title": "Two", "url": "https://b.example/2"}])
    );
    let asked = service.asked.lock().unwrap();
    assert_eq!(asked.len(), 3);
    assert_eq!(asked[0].0, "https://api.anthropic.com/v1/messages");
    assert_eq!(asked[0].1["tools"][0]["type"], "web_search_20260209");
    assert_eq!(asked[1].1["tools"][0]["type"], "web_search_20250305");
    // What it had found goes back with the request that goes on.
    assert_eq!(asked[2].1["messages"][1]["role"], "assistant");
    assert!(asked[0].1["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("latest version"));
    drop(asked);

    // OpenAI: the Responses API's search, its text and the pages it cites.
    let service = Service::saying(vec![Ok(json!({"output": [
        {"type": "web_search_call", "status": "completed"},
        {"type": "message", "content": [{"type": "output_text", "text": "It is 4.2.",
            "annotations": [{"type": "url_citation", "url": "https://c.example", "title": "C"}]}]}
    ]}))]);
    let found = search(
        &service,
        &options(ProviderName::Openai, None, false),
        "version",
    )
    .expect("found");
    assert_eq!(found["answer"], "It is 4.2.");
    assert_eq!(
        found["sources"],
        json!([{"title": "C", "url": "https://c.example"}])
    );
    let asked = service.asked.lock().unwrap();
    assert_eq!(asked[0].0, "https://api.openai.com/v1/responses");
    assert_eq!(asked[0].1["tools"], json!([{"type": "web_search"}]));
    drop(asked);

    // A search that failed says so, and is not an empty answer.
    let service = Service::saying(vec![Ok(json!({"stop_reason": "end_turn", "content": [
        {"type": "web_search_tool_result", "tool_use_id": "s1",
         "content": {"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"}}]}))]);
    let failed = search(
        &service,
        &options(ProviderName::Anthropic, None, false),
        "q",
    )
    .unwrap_err();
    assert!(failed.contains("max_uses_exceeded"), "{failed}");

    // The provider's own service searches. Another that speaks its API, and Kerf's hosted
    // model, are not known to: they read pages, and are not offered a search that fails.
    let both = ["web_fetch", "web_search"];
    assert_eq!(tools(options(ProviderName::Anthropic, None, false)), both);
    assert_eq!(
        tools(options(
            ProviderName::Openai,
            Some("https://api.openai.com/v1/"),
            false
        )),
        both
    );
    for other in [
        options(
            ProviderName::Openai,
            Some("http://localhost:11434/v1"),
            false,
        ),
        options(
            ProviderName::Anthropic,
            Some("https://api.anthropic.com.evil.example/v1"),
            false,
        ),
        options(ProviderName::Anthropic, None, true),
    ] {
        assert_eq!(tools(other), ["web_fetch"]);
    }
}

#[test]
fn a_page_is_read_as_its_words_and_read_on_from_where_it_was_cut() {
    let page = OnePage(Page {
        url: "https://docs.example/api".into(),
        status: 200,
        content_type: "text/html; charset=utf-8".into(),
        body:
            "<!doctype html><html><head><title>The  API</title>\
               <style>p { color: red }</style></head><body>\
               <script>track('secret')</script><!-- hidden -->\
               <h1>Scene3D</h1><p>Adds a box &amp; a sphere.</p>\
               <ul><li>size &lt; 4</li><li>caf&#233;</li><li>R&D, §§§§§§§ 3</li></ul></body></html>"
                .into(),
    });
    let read = fetch(&page, "https://docs.example/api", 0, 40_000).expect("read");
    assert_eq!(read["title"], "The API");
    assert_eq!(
        read["text"],
        "Scene3D\nAdds a box & a sphere.\nsize < 4\ncafé\nR&D, §§§§§§§ 3"
    );
    assert!(read.get("next").is_none());

    // Cut short, it says where to go on, and going on from there gives the rest.
    let whole = read["text"].as_str().unwrap().to_owned();
    let first = fetch(&page, "https://docs.example/api", 0, 10).unwrap();
    let next = first["next"].as_u64().expect("more to read") as usize;
    let rest = fetch(&page, "https://docs.example/api", next, 40_000).unwrap();
    assert_eq!(
        format!(
            "{}{}",
            first["text"].as_str().unwrap(),
            rest["text"].as_str().unwrap()
        ),
        whole
    );

    // Not a web address, not an answer, not text: said, and nothing handed on as a page.
    assert!(fetch(&page, "file:///etc/passwd", 0, 100).is_err());
    let missing = OnePage(Page {
        status: 404,
        url: "https://x.example".into(),
        ..Page::default()
    });
    assert!(fetch(&missing, "https://x.example", 0, 100)
        .unwrap_err()
        .contains("404"));
    let picture = OnePage(Page {
        status: 200,
        content_type: "image/png".into(),
        ..Page::default()
    });
    assert!(fetch(&picture, "https://x.example/a.png", 0, 100).is_err());
}

proptest! {
    /// No address of this machine or its network is one a page is read from, however it
    /// is written: as IPv4, or as IPv4 inside IPv6.
    #[test]
    fn no_address_of_this_machine_or_its_network_is_public(b in 0u8.., c in 0u8.., d in 0u8..) {
        for v4 in [
            Ipv4Addr::new(127, b, c, d),
            Ipv4Addr::new(10, b, c, d),
            Ipv4Addr::new(192, 168, c, d),
            Ipv4Addr::new(172, 16 + (b % 16), c, d),
            Ipv4Addr::new(169, 254, c, d),
            Ipv4Addr::new(100, 64 + (b % 64), c, d),
            Ipv4Addr::new(0, b, c, d),
        ] {
            prop_assert!(!public(IpAddr::V4(v4)), "{v4}");
            prop_assert!(!public(IpAddr::V6(v4.to_ipv6_mapped())), "{v4} mapped");
        }
    }
}

#[test]
fn the_public_web_is_public_and_a_machines_own_ipv6_is_not() {
    for address in ["8.8.8.8", "93.184.215.14", "2606:4700:4700::1111"] {
        assert!(public(address.parse().unwrap()), "{address}");
    }
    for address in [
        "::1",
        "::",
        "fe80::1",
        "fd00::1",
        "fc00::1",
        "ff02::1",
        "169.254.169.254",
    ] {
        assert!(!public(address.parse().unwrap()), "{address}");
    }
    assert!(!public(IpAddr::V6(Ipv6Addr::LOCALHOST)));
}
