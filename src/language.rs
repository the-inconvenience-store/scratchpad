pub const PLAIN_TEXT_ID: &str = "text";
const MINIMUM_DETECTION_CONFIDENCE: f32 = 0.55;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxDefinition {
    pub id: &'static str,
    pub label: &'static str,
}

// Adding a language is deliberately data-driven: add its GPUI Components grammar
// name and display label here, then add a detector alias below only if they differ.
pub const SYNTAXES: &[SyntaxDefinition] = &[
    SyntaxDefinition {
        id: PLAIN_TEXT_ID,
        label: "Plain Text",
    },
    SyntaxDefinition {
        id: "markdown",
        label: "Markdown",
    },
    SyntaxDefinition {
        id: "rust",
        label: "Rust",
    },
    SyntaxDefinition {
        id: "javascript",
        label: "JavaScript",
    },
    SyntaxDefinition {
        id: "typescript",
        label: "TypeScript",
    },
    SyntaxDefinition {
        id: "python",
        label: "Python",
    },
    SyntaxDefinition {
        id: "go",
        label: "Go",
    },
    SyntaxDefinition {
        id: "java",
        label: "Java",
    },
    SyntaxDefinition {
        id: "c",
        label: "C",
    },
    SyntaxDefinition {
        id: "cpp",
        label: "C++",
    },
    SyntaxDefinition {
        id: "csharp",
        label: "C#",
    },
    SyntaxDefinition {
        id: "html",
        label: "HTML",
    },
    SyntaxDefinition {
        id: "css",
        label: "CSS",
    },
    SyntaxDefinition {
        id: "json",
        label: "JSON",
    },
    SyntaxDefinition {
        id: "bash",
        label: "Shell",
    },
    SyntaxDefinition {
        id: "sql",
        label: "SQL",
    },
    SyntaxDefinition {
        id: "swift",
        label: "Swift",
    },
    SyntaxDefinition {
        id: "kotlin",
        label: "Kotlin",
    },
    SyntaxDefinition {
        id: "ruby",
        label: "Ruby",
    },
    SyntaxDefinition {
        id: "php",
        label: "PHP",
    },
    SyntaxDefinition {
        id: "lua",
        label: "Lua",
    },
    SyntaxDefinition {
        id: "toml",
        label: "TOML",
    },
    SyntaxDefinition {
        id: "yaml",
        label: "YAML",
    },
    SyntaxDefinition {
        id: "elixir",
        label: "Elixir",
    },
    SyntaxDefinition {
        id: "scala",
        label: "Scala",
    },
    SyntaxDefinition {
        id: "zig",
        label: "Zig",
    },
];

pub fn syntax_by_id(id: &str) -> SyntaxDefinition {
    SYNTAXES
        .iter()
        .copied()
        .find(|syntax| syntax.id == id)
        .unwrap_or(SYNTAXES[0])
}

pub fn syntax_for_path(path: &std::path::Path) -> Option<SyntaxDefinition> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let id = match extension.as_str() {
        "md" | "markdown" => "markdown",
        "rs" => "rust",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "py" | "pyw" => "python",
        "go" => "go",
        "java" => "java",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "cs" => "csharp",
        "html" | "htm" => "html",
        "css" => "css",
        "json" => "json",
        "sh" | "bash" | "zsh" => "bash",
        "sql" => "sql",
        "swift" => "swift",
        "kt" | "kts" => "kotlin",
        "rb" => "ruby",
        "php" => "php",
        "lua" => "lua",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "ex" | "exs" => "elixir",
        "scala" | "sc" => "scala",
        "zig" => "zig",
        "txt" => PLAIN_TEXT_ID,
        _ => return None,
    };
    Some(syntax_by_id(id))
}

pub fn detect_syntax(source: &str) -> SyntaxDefinition {
    if source.trim().is_empty() {
        return syntax_by_id(PLAIN_TEXT_ID);
    }

    if looks_like_markdown(source) {
        return syntax_by_id("markdown");
    }

    let detection = betlang::detect(source);
    let Some((confidence, language)) = detection.top_languages().next() else {
        return syntax_by_id(PLAIN_TEXT_ID);
    };
    if confidence < MINIMUM_DETECTION_CONFIDENCE {
        return syntax_by_id(PLAIN_TEXT_ID);
    }

    let id = match language.slug() {
        "shell" => "bash",
        "cs" => "csharp",
        slug => slug,
    };
    syntax_by_id(id)
}

fn looks_like_markdown(source: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("# ")
            || line.starts_with("## ")
            || line.starts_with("### ")
            || line.starts_with("> ")
            || line.starts_with("- [")
            || line.starts_with("```")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_syntax_should_default_to_plain_text_when_content_is_ambiguous() {
        assert_eq!(detect_syntax(""), syntax_by_id(PLAIN_TEXT_ID));
        assert_eq!(detect_syntax("hello"), syntax_by_id(PLAIN_TEXT_ID));
    }

    #[test]
    fn detect_syntax_should_recognize_markdown() {
        assert_eq!(
            detect_syntax("# Notes\n\n- [ ] Write tests"),
            syntax_by_id("markdown")
        );
    }

    #[test]
    fn detect_syntax_should_recognize_popular_programming_languages() {
        assert_eq!(
            detect_syntax("fn main() {\n    println!(\"hello\");\n}"),
            syntax_by_id("rust")
        );
        assert_eq!(
            detect_syntax("def greet(name):\n    print(f\"Hello, {name}\")\n\ngreet(\"world\")"),
            syntax_by_id("python")
        );
    }

    #[test]
    fn syntax_for_path_should_use_the_file_extension() {
        assert_eq!(
            syntax_for_path(std::path::Path::new("script.py")),
            Some(syntax_by_id("python"))
        );
    }
}
