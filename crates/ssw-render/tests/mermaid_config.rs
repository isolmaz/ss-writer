//! `%%{init}%%` directives, front matter and error classification of `render_mermaid`.

use std::time::Duration;

use ssw_render::mermaid::{
    MAX_SOURCE_CHARS, MermaidOutcome, MermaidTheme, UnsupportedReason, render_mermaid_within,
};

const LIMIT: Duration = Duration::from_secs(120);

fn svg_of(src: &str, theme: MermaidTheme) -> String {
    match render_mermaid_within(src, theme, LIMIT) {
        MermaidOutcome::Diagram(_, svg) => svg,
        MermaidOutcome::Unsupported { reason } => panic!("unsupported: {reason}"),
    }
}

fn reason_of(src: &str) -> UnsupportedReason {
    match render_mermaid_within(src, MermaidTheme::Light, LIMIT) {
        MermaidOutcome::Unsupported { reason } => reason,
        MermaidOutcome::Diagram(..) => panic!("diagram unexpectedly rendered"),
    }
}

const FLOW: &str = "flowchart LR\n  A[Start] --> B[End]\n";

#[test]
fn init_directive_switches_theme() {
    let plain = svg_of(FLOW, MermaidTheme::Light);
    let dark = svg_of(
        &format!("%%{{init: {{\"theme\": \"dark\"}}}}%%\n{FLOW}"),
        MermaidTheme::Light,
    );
    assert!(!plain.contains("#333333"));
    assert!(dark.contains("#333333"));
}

#[test]
fn multiline_directive_and_theme_variables_apply() {
    let svg = svg_of(
        &format!(
            "%%{{\n  init: {{\n    \"themeVariables\": {{\"primaryColor\": \"#123456\"}}\n  }}\n}}%%\n{FLOW}"
        ),
        MermaidTheme::Light,
    );
    assert!(svg.contains("#123456"));
}

#[test]
fn front_matter_config_applies_and_directive_overrides_it() {
    let front = format!("---\nconfig:\n  theme: dark\n---\n{FLOW}");
    assert!(svg_of(&front, MermaidTheme::Light).contains("#333333"));

    let overridden = format!(
        "---\nconfig:\n  theme: dark\n---\n%%{{init: {{\"theme\": \"modern\"}}}}%%\n{FLOW}"
    );
    assert!(!svg_of(&overridden, MermaidTheme::Dark).contains("#333333"));
}

#[test]
fn click_links_keep_only_destinations_that_cannot_run_script() {
    let links = [
        ("A", "https://e.com/a", true),
        ("B", "http://e.com/b", true),
        ("C", "mailto:x@e.com", true),
        ("D", "docs/page.html", true),
        ("E", "docs/a:b", true),
        ("F", "javascript:alert(1)", false),
        ("G", "java script:alert(2)", false),
        ("H", "data:text/html,x", false),
        ("I", "vbscript:x", false),
    ];
    let mut src = String::from("flowchart LR\n");
    for pair in links.windows(2) {
        src.push_str(&format!("  {} --> {}\n", pair[0].0, pair[1].0));
    }
    for (id, url, _) in links {
        src.push_str(&format!("  click {id} \"{url}\"\n"));
    }
    let svg = svg_of(&src, MermaidTheme::Light);
    for (_, url, kept) in links {
        assert_eq!(svg.contains(&format!("href=\"{url}\"")), kept, "{url}");
    }
    assert!(!svg.contains("alert"));
}

#[test]
fn colors_and_fonts_cannot_smuggle_markup_into_the_svg() {
    // Closes the attribute, adds an element and leaves the rest well-formed.
    let payload = "#fff\"/><script>alert(1)</script><rect fill=\"#fff";
    let variable = |name: &str| {
        let value = payload.replace('"', "\\\"");
        format!("%%{{init: {{\"themeVariables\": {{\"{name}\": \"{value}\"}}}}}}%%\n{FLOW}")
    };
    assert!(matches!(
        reason_of(&variable("background")),
        UnsupportedReason::Svg(_)
    ));
    for src in [
        variable("fontFamily"),
        variable("lineColor"),
        format!("{FLOW}  style A fill:{payload}\n"),
        format!("{FLOW}  classDef c stroke:{payload}\n  class A c\n"),
        format!("{FLOW}  linkStyle 0 stroke:{payload}\n"),
    ] {
        match render_mermaid_within(&src, MermaidTheme::Light, LIMIT) {
            MermaidOutcome::Diagram(_, svg) => assert!(!svg.contains("<script"), "{src}"),
            MermaidOutcome::Unsupported { .. } => {}
        }
    }
}

#[test]
fn oversized_diagrams_are_refused_before_any_work() {
    let padded = |chars: usize| {
        let mut src = format!("{FLOW}%% ");
        src.extend(std::iter::repeat_n('ü', chars - src.chars().count()));
        src
    };
    svg_of(&padded(MAX_SOURCE_CHARS), MermaidTheme::Light);
    assert_eq!(
        reason_of(&padded(MAX_SOURCE_CHARS + 1)),
        UnsupportedReason::TooLarge
    );
}

#[test]
fn a_short_line_cannot_ask_for_millions_of_edges() {
    let nodes = |prefix: &str| {
        let ids: Vec<String> = (0..2_000).map(|i| format!("{prefix}{i}")).collect();
        ids.join(" & ")
    };
    let src = format!("flowchart LR\n{} --> {}\n", nodes("a"), nodes("b"));
    assert!(src.chars().count() < MAX_SOURCE_CHARS);
    assert!(matches!(reason_of(&src), UnsupportedReason::Syntax(_)));
}

#[test]
fn font_is_segoe_ui_unless_configured() {
    assert!(svg_of(FLOW, MermaidTheme::Light).contains("Segoe UI"));
    let svg = svg_of(
        &format!("%%{{init: {{\"fontFamily\": \"Cascadia Mono\"}}}}%%\n{FLOW}"),
        MermaidTheme::Light,
    );
    assert!(svg.contains("Cascadia Mono"));
}

#[test]
fn unsupported_diagram_types_fall_back() {
    assert_eq!(
        reason_of("sankey-beta\n\nA,B,10\n"),
        UnsupportedReason::DiagramType("sankey-beta")
    );
    assert_eq!(
        reason_of("block-beta\n  columns 2\n  a b\n"),
        UnsupportedReason::DiagramType("block")
    );
}

#[test]
fn invalid_sources_are_syntax_errors() {
    assert!(matches!(
        reason_of("this is not mermaid"),
        UnsupportedReason::Syntax(_)
    ));
    assert!(matches!(reason_of(""), UnsupportedReason::Syntax(_)));
    assert!(matches!(
        reason_of("%%{init: nope}%%\nflowchart LR\nA-->B"),
        UnsupportedReason::Syntax(_)
    ));
}
