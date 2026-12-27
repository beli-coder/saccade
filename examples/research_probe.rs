//! Manual live smoke test for the optional research tools.
//!
//! Usage:
//!   cargo run --example research_probe -- <tool> <json-arguments>
//!   cargo run --example research_probe -- --suite
//!
//! `--suite` runs one real request per key-less provider (Wikipedia, Wikidata,
//! arXiv, Crossref, PubMed, webpage reader). `web_search` needs a SearXNG URL
//! and is only exercised when `SACCADE_SEARXNG_URL` is set. This example makes
//! real network calls; it is never run by `cargo test`.

use saccade::config::{Config, SearchMode};
use saccade::research;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cfg = Config::default();
    cfg.research.mode = SearchMode::Automatic;
    if let Ok(u) = std::env::var("SACCADE_SEARXNG_URL") {
        cfg.research.searxng_url = u;
    }
    cfg.research.user_agent_contact = "saccade-probe".into();

    if args.first().map(String::as_str) == Some("--suite") {
        let mut cases: Vec<(&str, String)> = vec![
            ("search_wikipedia", r#"{"query":"Curie temperature","limit":2}"#.into()),
            ("read_wikipedia", r#"{"title":"Curie temperature"}"#.into()),
            ("query_wikidata", r#"{"query":"Q42"}"#.into()),
            ("search_arxiv", r#"{"query":"transformer attention","limit":2}"#.into()),
            ("read_arxiv", r#"{"id":"1706.03762"}"#.into()),
            ("search_papers", r#"{"query":"ferromagnetism curie temperature","limit":2}"#.into()),
            ("lookup_doi", r#"{"doi":"10.1038/nature12373"}"#.into()),
            ("search_pubmed", r#"{"query":"ferritin iron deficiency","limit":2}"#.into()),
            ("read_pubmed", r#"{"pmid":"27159321"}"#.into()),
            ("read_webpage", r#"{"url":"https://en.wikipedia.org/wiki/Ferromagnetism","query":"curie temperature"}"#.into()),
        ];
        if !cfg.research.searxng_url.trim().is_empty() {
            cases.insert(0, ("web_search", r#"{"query":"rust programming language","limit":2}"#.into()));
        }
        let mut ok = 0;
        for (tool, a) in cases {
            let start = std::time::Instant::now();
            match research::execute(cfg.clone(), tool, &a).await {
                Ok(text) => {
                    ok += 1;
                    let first: String = text.lines().take(4).collect::<Vec<_>>().join(" | ");
                    println!(
                        "OK   {tool:<17} {:>5} ms  {} chars  {first}",
                        start.elapsed().as_millis(),
                        text.chars().count()
                    );
                }
                Err(e) => println!("FAIL {tool:<17} {:>5} ms  {e}", start.elapsed().as_millis()),
            }
        }
        println!("{ok}/{count} providers answered", count = if cfg.research.searxng_url.trim().is_empty() { 10 } else { 11 });
        return;
    }
    if args.len() < 2 {
        eprintln!("usage: research_probe <tool> <json-arguments> | --suite");
        std::process::exit(2);
    }
    match research::execute(cfg, &args[0], &args[1]).await {
        Ok(text) => println!("{text}"),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
