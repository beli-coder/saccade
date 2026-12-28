//! Ad-hoc payload audit: prints the exact char and estimated-token cost of each
//! section of a default Saccade request. Run with:
//!   cargo test --test audit_dump -- --nocapture

use saccade::chat::{
    self, ChatMessage, ImageAttachment, estimate_schema_tokens, estimate_tokens_text, estimate_tools_tokens,
};
use saccade::config::{Config, SearchMode};
use saccade::tools;

fn show(label: &str, text: &str) {
    println!(
        "{label:<38} {:>7} chars {:>6} est.tok {:>5} words",
        text.chars().count(),
        estimate_tokens_text(text),
        text.split_whitespace().count()
    );
}

#[test]
fn print_breakdown() {
    let cfg = Config::default();
    let tools_on = cfg.tools.enabled;
    let base = cfg.system_prompt.trim_end();
    show("system_prompt (configured)", base);
    show("TOOLS_ACTIVE_NOTE", chat::TOOLS_ACTIVE_NOTE);
    for mode in [SearchMode::Offline, SearchMode::Automatic, SearchMode::Research] {
        show(&format!("research addendum {mode:?}"), saccade::research::prompt_addendum(mode));
    }
    let sys = chat::build_system_prompt(&cfg.system_prompt, tools_on, cfg.research.mode);
    show("system (full, Offline+tools)", &sys);

    let specs = tools::specs_for(&cfg.tools);
    println!("-- local tools ({} specs, {} chars, {} est.tok)", specs.len(),
        serde_json::to_string(&specs).unwrap().chars().count(),
        estimate_tools_tokens(&specs));
    for s in &specs {
        let name = s["function"]["name"].as_str().unwrap_or("?");
        let t = serde_json::to_string(s).unwrap();
        println!("   {name:<18} {:>5} chars {:>5} est.tok", t.chars().count(), estimate_schema_tokens(&t));
    }
    let rs = saccade::research::specs();
    let r = serde_json::to_string(&rs).unwrap();
    println!("-- research tools ({} specs, {} chars, {} est.tok)", rs.len(), r.chars().count(), estimate_tools_tokens(&rs));
    for s in &rs {
        let name = s["function"]["name"].as_str().unwrap_or("?");
        let t = serde_json::to_string(s).unwrap();
        println!("   {name:<18} {:>5} chars {:>5} est.tok", t.chars().count(), estimate_schema_tokens(&t));
    }
    let all_chars = serde_json::to_string(&specs).unwrap().chars().count()+r.chars().count();
    println!("-- tools array wrapper overhead (approx): {}", all_chars);

    let time = chat::local_time_line();
    show("live time line", &time);

    let user = "Can you explain this problem and check my work? The block is pulled on a rough surface and I need the acceleration.";
    show("sample user text", user);
    let mut sample = vec![ChatMessage::user(user)];
    chat::inject_live_time(
        &mut chat::messages_to_api(&sys, &sample),
        &time,
    );
    let _ = &mut sample;

    // Image costs at the default screenshot settings.
    for (w, h) in [(2560u32, 1600u32), (1707, 1067), (1600, 1000), (1280, 800), (1024, 640), (800, 500)] {
        let mut img = image::RgbaImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([(x % 256) as u8, ((x / 7 + y) % 256) as u8, 128, 255]);
        }
        let att = saccade::attachments::encode_image(
            &img, cfg.screenshot.format, cfg.screenshot.jpeg_quality, cfg.screenshot.max_edge, cfg.screenshot.max_pixels, Some("sample".into())
        ).unwrap();
        let bytes = (att.data_b64.len() as f64 * 3.0 / 4.0) as usize;
        println!("-- image {w}x{h} -> sent {}x{} {} jpeg ~{} KB, b64 {} chars, Saccade est {} tok",
            att.width, att.height, att.mime, bytes / 1024, att.data_b64.len(), chat::estimate_image_tokens(&att, chat::VisionModel::Qwen35));
    }
    let att = ImageAttachment { mime: "image/jpeg".into(), data_b64: "A".repeat(1000), width: 1600, height: 1000, label: Some("screenshot".into()) };
    println!("-- sample image in history: est {} tok (Qwen3.5 32-px grid), {} tok (Gemma4 / Nemotron E4B, budget 1120)", chat::estimate_image_tokens(&att, chat::VisionModel::Qwen35), chat::estimate_image_tokens(&att, chat::VisionModel::Gemma4 { budget: 1120 }));

    let ctx: u32 = cfg.backends.primary.context_tokens;
    let max: u32 = cfg.backends.primary.max_tokens;
    let reserved = estimate_tokens_text(&sys) + estimate_tools_tokens(&specs) + chat::REQUEST_SAFETY_TOKENS;
    let budget = ctx.saturating_sub(max).saturating_sub(reserved).max(128);
    println!("-- trim budget: context {ctx} - max_tokens {max} - reserved {reserved} -> history budget {budget}");
    let total_non_image = estimate_tokens_text(&sys) + estimate_tools_tokens(&specs) + estimate_tokens_text(user) + estimate_tokens_text(&time);
    println!("-- Saccade estimate WITHOUT image, no history, Offline+tools: {total_non_image} tok");
    println!("-- Saccade estimate WITH one image (+{} tok): {}", chat::estimate_image_tokens(&att, chat::VisionModel::Qwen35), total_non_image + chat::estimate_image_tokens(&att, chat::VisionModel::Qwen35));
    println!("-- Saccade estimate WITHOUT image, Automatic+tools (research specs): {} tok",
        total_non_image + estimate_tools_tokens(&rs));
}
