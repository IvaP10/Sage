//! Read the current plain, one-command-per-line corpus in source order.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub number: usize,
    pub source_line: usize,
    pub section: String,
    pub command: String,
}

/// Never silently reuse or skip the retired numbered/sectioned corpus format.
pub fn parse_commands(source: &str) -> Result<Vec<Command>> {
    let mut commands = Vec::new();
    for (index, raw) in source.trim_start_matches('\u{feff}').lines().enumerate() {
        let command = raw.trim();
        if command.is_empty() {
            continue;
        }
        let legacy_number = command.split_once('.').is_some_and(|(prefix, suffix)| {
            !prefix.is_empty()
                && prefix.bytes().all(|c| c.is_ascii_digit())
                && (suffix.is_empty() || suffix.starts_with(char::is_whitespace))
        });
        ensure!(
            !command.starts_with("===") && !legacy_number,
            "Retired corpus format on line {}; use the current plain command file",
            index + 1
        );
        commands.push(Command {
            number: commands.len() + 1,
            source_line: index + 1,
            section: "COMMANDS".into(),
            command: command.to_owned(),
        });
    }
    ensure!(!commands.is_empty(), "No commands found");
    Ok(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_plain_line_and_its_punctuation_are_preserved() {
        let rows = parse_commands(
            "\u{feff}Open arbitrary editor\r\n\r\nOpen crates.io\nWhat's 2.5 times 4?\n",
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].source_line, 3);
        assert_eq!(rows[1].command, "Open crates.io");
        assert_eq!(rows[2].number, 3);
    }

    #[test]
    fn case_count_comes_only_from_the_input() {
        for size in [1, 7, 301] {
            let source = (0..size)
                .map(|i| format!("Synthetic request {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(parse_commands(&source).unwrap().len(), size);
        }
    }

    #[test]
    fn empty_or_legacy_formats_are_rejected() {
        for source in [
            "",
            "001. Old command",
            "=== BASIC ===\nOld command",
            "Current command\n002. Old command",
        ] {
            assert!(parse_commands(source).is_err(), "{source}");
        }
    }
}
