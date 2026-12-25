//! The description of a skill, from the YAML block at the start of its SKILL.md
//! (<https://agentskills.io/specification>) or from its text.
use serde::Deserialize;
use serde_json::Value;

/// The limit of the specification.
const MAX_DESCRIPTION_CHARS: usize = 1024;
const MAX_TEXT_DESCRIPTION_CHARS: usize = 200;

/// All other fields are ignored.
#[derive(Deserialize)]
struct Frontmatter {
    #[serde(default)]
    name: Value,
    #[serde(default)]
    description: Value,
}

/// Returns `None` when there is neither a description nor any text to take it from.
pub(super) fn description(
    directory: &str,
    content: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let start = content.strip_prefix('\u{feff}').unwrap_or(content);
    let (first, rest) = start.split_once('\n').unwrap_or((start, ""));
    if first.trim_end() != "---" {
        return first_text_line(content);
    }
    let Some((yaml, body)) = split_at_closing_line(rest) else {
        warnings.push("the frontmatter is not closed by a line with ---".to_string());
        return first_text_line(rest);
    };
    let frontmatter = match serde_saphyr::from_str::<Frontmatter>(yaml) {
        Ok(frontmatter) => frontmatter,
        Err(error) => {
            // Without the excerpt of the file, which has several lines.
            let error = error.without_snippet();
            warnings.push(format!("the frontmatter is not valid: {error}"));
            return first_text_line(body);
        }
    };
    if let Value::String(name) = &frontmatter.name
        && name != directory
    {
        warnings.push(format!(
            "the frontmatter has the name {name:?}, but the directory name is used"
        ));
    }
    let description = frontmatter.description.as_str().unwrap_or_default();
    let description = description
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if description.is_empty() {
        warnings.push("the frontmatter has no description text".to_string());
        return first_text_line(body);
    }
    match description.char_indices().nth(MAX_DESCRIPTION_CHARS) {
        Some((end, _)) => {
            warnings.push(format!(
                "the description was cut to {MAX_DESCRIPTION_CHARS} characters"
            ));
            Some(description[..end].to_string())
        }
        None => Some(description),
    }
}

fn split_at_closing_line(text: &str) -> Option<(&str, &str)> {
    let mut position = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some((&text[..position], &text[position + line.len()..]));
        }
        position += line.len();
    }
    None
}

fn first_text_line(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim();
        (!line.is_empty() && !is_atx_heading(line))
            .then(|| line.chars().take(MAX_TEXT_DESCRIPTION_CHARS).collect())
    })
}

fn is_atx_heading(line: &str) -> bool {
    let hash_count = line.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&hash_count) {
        return false;
    }
    match line[hash_count..].chars().next() {
        None => true,
        Some(character) => character.is_whitespace(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(content: &str) -> (Option<String>, Vec<String>) {
        let mut warnings = Vec::new();
        let description = description("demo", content, &mut warnings);
        (description, warnings)
    }

    fn assert_describes(content: &str, expected: &str) {
        assert_eq!(
            describe(content),
            (Some(expected.to_string()), vec![]),
            "{content:?}"
        );
    }

    #[test]
    fn description_comes_from_the_frontmatter() {
        let standard = "---\nname: demo\ndescription: Demo skill\n---\n# Demo\nbody\n";
        assert_describes(standard, "Demo skill");
        assert_describes(&standard.replace('\n', "\r\n"), "Demo skill");
        assert_describes(&format!("\u{feff}{standard}"), "Demo skill");
        // The body does not matter, and fields that the runtime does not use are no problem.
        assert_describes(
            "---\nname: demo\nlicense: MIT\nallowed-tools: Bash(git:*) Read\nmetadata:\n  a: 'b'\n  list: [1, 2]\nunknown: true\ndescription: \"x: y\"\n---\n# Only a heading",
            "x: y",
        );
        for text in [
            "description: |\n  one\n  two\n\n  three\n",
            "description: >-\n  one\n  two\n\n  three\n",
            "description: \"one\\ntwo\\r\\n\\nthree\"\n",
        ] {
            assert_describes(&format!("---\n{text}---\n"), "one two three");
        }
    }

    #[test]
    fn long_descriptions_are_cut_and_other_names_are_reported() {
        let content = |text: &str| format!("---\nname: demo\ndescription: {text}\n---\n");
        assert_describes(&content(&"你".repeat(1024)), &"你".repeat(1024));
        assert_eq!(
            describe(&content(&"你".repeat(1025))),
            (
                Some("你".repeat(1024)),
                vec!["the description was cut to 1024 characters".to_string()]
            )
        );
        assert_eq!(
            describe("---\nname: other\ndescription: Demo skill\n---\n"),
            (
                Some("Demo skill".to_string()),
                vec![
                    "the frontmatter has the name \"other\", but the directory name is used"
                        .to_string()
                ]
            )
        );
    }

    #[test]
    fn unusable_frontmatter_falls_back_to_the_text_with_one_warning() {
        for frontmatter in [
            "description: [broken",
            "description: Use when: always",
            "description: a\ndescription: b",
            "just a sentence",
            "",
            "name: demo",
            "description:",
            "description: '  '",
            "description: [a, b]",
            "description: 5",
        ] {
            let content = format!("---\n{frontmatter}\n---\n# Demo\nText of the skill.\n");
            let (description, warnings) = describe(&content);
            assert_eq!(
                description.as_deref(),
                Some("Text of the skill."),
                "{frontmatter}"
            );
            assert_eq!(warnings.len(), 1, "{frontmatter}: {warnings:?}");
            assert!(!warnings[0].contains('\n'), "{warnings:?}");
            assert_eq!(
                describe(&format!("---\n{frontmatter}\n---\n# Demo\n")).0,
                None
            );
        }

        let (description, warnings) = describe("---\n\n# Demo\nText of the skill.\n");
        assert_eq!(description.as_deref(), Some("Text of the skill."));
        assert_eq!(
            warnings,
            ["the frontmatter is not closed by a line with ---"]
        );
    }

    #[test]
    fn repeated_aliases_cannot_use_up_the_memory() {
        let mut yaml = "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n".to_string();
        for level in 1..30 {
            let aliases = vec![format!("*a{}", level - 1); 10].join(", ");
            yaml += &format!("a{level}: &a{level} [{aliases}]\n");
        }
        let content = format!("---\n{yaml}description: *a29\n---\nText\n");
        assert_eq!(describe(&content).0.as_deref(), Some("Text"));
    }

    #[test]
    fn text_without_frontmatter_is_used_as_before() {
        assert_describes("# Demo\n\nFirst line.\nSecond.\n", "First line.");
        assert_describes("Text\n---\nmore\n---\n", "Text");
        assert_describes(&"你".repeat(201), &"你".repeat(200));
        assert_eq!(describe("# Demo\n## Part\n"), (None, vec![]));
        assert_eq!(describe(""), (None, vec![]));
    }
}
