//! Keep operator evidence and public flag spellings in sync with Clap.
use std::collections::{BTreeMap, BTreeSet};

use clap::{ArgAction, Command, CommandFactory};
use rss_ai_news_cli::args::Cli;

const MATRIX: &str = include_str!("../../../docs/operations/user-journeys.md");
const ROOT: &str = "根命令";
const FLAG_HEADER: &str = "| 参数位置 | 公开拼写 | 对应旅程 | 已核验行为和边界 |";

fn cells(line: &str) -> Option<Vec<&str>> {
    let row = line.trim().strip_prefix('|')?.strip_suffix('|')?;
    Some(row.split('|').map(str::trim).collect())
}

fn journey_commands() -> BTreeMap<&'static str, &'static str> {
    MATRIX
        .lines()
        .filter_map(cells)
        .filter(|row| row[0].starts_with("J-"))
        .map(|row| (row[0], row[1]))
        .collect()
}

fn walk_commands(command: &Command, scope: &str, visit: &mut impl FnMut(&Command, &str, bool)) {
    let mut children = command
        .get_subcommands()
        .filter(|c| c.get_name() != "help" && !c.is_hide_set())
        .peekable();
    visit(command, scope, children.peek().is_none());
    for child in children {
        let path = if scope == ROOT {
            child.get_name().to_string()
        } else {
            format!("{scope} {}", child.get_name())
        };
        walk_commands(child, &path, visit);
    }
}

#[test]
fn every_public_command_has_a_user_journey() {
    let mut actual = BTreeSet::new();
    walk_commands(&Cli::command(), ROOT, &mut |_, path, leaf| {
        if leaf {
            actual.insert(path.to_owned());
        }
    });
    let documented: BTreeSet<_> = journey_commands()
        .values()
        .map(|command| command.to_string())
        .collect();
    assert_eq!(actual, documented, "command drift in user-journeys.md");
}

#[test]
fn every_public_flag_spelling_maps_to_an_existing_user_journey() {
    let mut command = Cli::command();
    command.build(); // Include flattened options and propagate future global(true) flags.
    let mut actual = BTreeSet::new();
    walk_commands(&command, ROOT, &mut |cmd, scope, _| {
        for arg in cmd.get_arguments().filter(|arg| !arg.is_hide_set()) {
            if matches!(
                (arg.get_id().as_str(), arg.get_action()),
                ("help", ArgAction::Help) | ("version", ArgAction::Version)
            ) {
                continue;
            }
            for long in arg
                .get_long()
                .into_iter()
                .chain(arg.get_visible_aliases().into_iter().flatten())
            {
                actual.insert((scope.to_string(), format!("--{long}")));
            }
            for short in arg
                .get_short()
                .into_iter()
                .chain(arg.get_visible_short_aliases().into_iter().flatten())
            {
                actual.insert((scope.to_string(), format!("-{short}")));
            }
        }
    });

    let journeys = journey_commands();
    let mut documented = BTreeSet::new();
    let mut table = MATRIX.lines().skip_while(|line| line.trim() != FLAG_HEADER);
    assert!(table.next().is_some(), "missing public flag table");
    table.next().expect("Markdown table separator");
    for row in table.map_while(cells) {
        let [scope, flags, refs, feedback] = row.as_slice() else {
            panic!("malformed public flag row {row:?}");
        };
        assert!(
            !feedback.is_empty(),
            "{scope} {flags}: missing coverage boundary"
        );
        let mut own_journey = false;
        for id in refs.split(',').map(str::trim) {
            let command = journeys
                .get(id)
                .unwrap_or_else(|| panic!("{scope} {flags}: unknown journey {id}"));
            own_journey |= *scope == ROOT || command == scope;
        }
        assert!(
            own_journey,
            "{scope} {flags}: expected a journey for this command"
        );
        for flag in flags.split_whitespace() {
            let spelling = flag
                .strip_prefix('`')
                .and_then(|s| s.strip_suffix('`'))
                .expect("backticked flag");
            assert!(
                documented.insert((scope.to_string(), spelling.to_string())),
                "{scope} {spelling} documented twice"
            );
        }
    }
    assert_eq!(actual, documented, "public flag drift in user-journeys.md");
}
