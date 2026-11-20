//! Ground explicit schedule operands before planning. Future instructions
//! use the ordinary intent grammar to determine file scopes without I/O.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc, Weekday};

use crate::{
    contracts::{Effect, ResourceScope},
    domain::{Action, Task},
    intent::{CompiledIntent, quoted_literal, strip_prefix_ascii, strip_request_preamble},
    schedule_control::{FileCondition, ScheduleRequest, ScheduleTrigger},
};

pub(crate) const DESCRIPTION: &str = "Create a schedule for the bound future file request. Review covers the exact trigger, folders and run limits.";
pub(crate) const FILE_PLAN_MARKER: &str = "schedule_literal_file_plan_v1";

// The native scheduler uses the same review defaults for recurrence.
const REVIEW_DAYS: i64 = 30;
const RECURRING_RUNS: u32 = 100;

pub(crate) fn for_task(task: &Task) -> Option<Action> {
    if task.background
        || task.workflow_run
        || task.is_setup_check()
        || task.intent.is_some()
        || task.continuation_of.is_some()
        || task.compiled_routine.is_some()
        || !task.actions.is_empty()
    {
        return None;
    }
    let schedule = parse(&task.request, task.created_at)?;
    Some(Action::CreateSchedule { schedule })
}

fn parse(request: &str, created_at: DateTime<Utc>) -> Option<ScheduleRequest> {
    if request.len() > crate::intent::MAX_INTENT_BYTES || request.chars().any(char::is_control) {
        return None;
    }
    let request = request.trim();
    let text = strip_request_preamble(strip_prefix_ascii(request, "Hey Sage, ").unwrap_or(request));
    let (trigger, instructions) = if let Some(rest) = strip_prefix_ascii(text, "when ") {
        condition(rest)?
    } else {
        let (header, instructions) = text.split_once(',')?;
        let header = header.trim();
        let trigger = if let Some(recurrence) = strip_prefix_ascii(header, "every ") {
            weekly(recurrence)?
        } else {
            ScheduleTrigger::Once {
                at: DateTime::parse_from_rfc3339(strip_prefix_ascii(header, "at ")?)
                    .ok()?
                    .with_timezone(&Utc),
            }
        };
        (trigger, instructions.trim())
    };
    let instructions = if let ScheduleTrigger::FileCondition {
        path,
        condition: FileCondition::FileExists,
    } = &trigger
        && instructions
            .trim_end_matches(['.', '!', '?'])
            .eq_ignore_ascii_case("read it")
    {
        format!("Read \"{}\"", path.to_str()?)
    } else {
        instructions.to_owned()
    };
    let (_, mut roots) = file_operands(&instructions)?;
    if let ScheduleTrigger::FileCondition { path, .. } = &trigger {
        add_scope(&mut roots, path.parent()?, Effect::Read);
    }
    if let ScheduleTrigger::FolderChanged { path } = &trigger {
        add_scope(&mut roots, path, Effect::Read);
    }
    let mut expires_at = created_at + Duration::days(REVIEW_DAYS);
    let maximum_runs = match &trigger {
        ScheduleTrigger::Once { at } => {
            expires_at = expires_at.max(*at + Duration::hours(1));
            1
        }
        ScheduleTrigger::FileCondition { .. } => 1,
        _ => RECURRING_RUNS,
    };
    let schedule = ScheduleRequest {
        name: crate::knowledge::clipped(&instructions, 100),
        instructions,
        trigger,
        resources: roots
            .into_iter()
            .map(|(root, effects)| ResourceScope { root, effects })
            .collect(),
        expires_at,
        maximum_runs,
    };
    schedule.validate().ok()?;
    Some(schedule)
}

fn add_scope(roots: &mut BTreeMap<PathBuf, BTreeSet<Effect>>, root: &Path, effect: Effect) {
    roots.entry(root.to_path_buf()).or_default().insert(effect);
}

type FileScopes = BTreeMap<PathBuf, BTreeSet<Effect>>;

fn file_operands(instructions: &str) -> Option<(CompiledIntent, FileScopes)> {
    let intent =
        if let Some(organization) = crate::folder_organization_request::parse(instructions, &[]) {
            if organization.preview || organization.is_topic_based() {
                return None;
            }
            CompiledIntent {
                steps: vec![crate::intent::IntentStep {
                    action: Action::OrganizeFolder { organization },
                    dependencies: BTreeSet::new(),
                }],
            }
        } else {
            crate::intent::compile(instructions, &[])?
        };
    let mut roots = BTreeMap::new();
    for step in &intent.steps {
        match &step.action {
            Action::ReadFile { path, .. } => add_scope(&mut roots, path.parent()?, Effect::Read),
            Action::ListDirectory { path, .. } => add_scope(&mut roots, path, Effect::Read),
            Action::CreateFolder { path } => add_scope(&mut roots, path.parent()?, Effect::Create),
            Action::OrganizeFolder { organization } => {
                add_scope(&mut roots, &organization.root, Effect::Read);
                add_scope(&mut roots, &organization.root, Effect::Create);
            }
            _ => return None,
        }
    }
    Some((intent, roots))
}

pub(crate) fn file_plan(instructions: &str) -> Option<CompiledIntent> {
    file_operands(instructions).map(|(plan, _)| plan)
}

fn condition(text: &str) -> Option<(ScheduleTrigger, &str)> {
    if let Some(tail) = strip_prefix_ascii(text, "files change in ") {
        let (path, tail) = quoted_literal(tail)?;
        return Some((
            ScheduleTrigger::FolderChanged {
                path: exact_path(path)?,
            },
            tail.trim_start().strip_prefix(',')?.trim(),
        ));
    }
    let text = strip_prefix_ascii(text, "the ").unwrap_or(text);
    let (file, reference) = if let Some(tail) = strip_prefix_ascii(text, "file ") {
        (true, tail)
    } else {
        (false, strip_prefix_ascii(text, "folder ")?)
    };
    let (path, tail) = quoted_literal(reference)?;
    let (predicate, instructions) = tail.split_once(',')?;
    let condition = match (file, predicate.trim().to_ascii_lowercase().as_str()) {
        (true, "exists" | "is present") => FileCondition::FileExists,
        (true, "is absent" | "is missing") => FileCondition::FileAbsent,
        (false, "exists" | "is present") => FileCondition::FolderExists,
        _ => return None,
    };
    Some((
        ScheduleTrigger::FileCondition {
            path: exact_path(path)?,
            condition,
        },
        instructions.trim(),
    ))
}

fn exact_path(value: &str) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    crate::resources::validate_file_path(&path).ok()?;
    Some(path)
}

fn weekly(recurrence: &str) -> Option<ScheduleTrigger> {
    let recurrence = recurrence.to_ascii_lowercase();
    let (days, time) = recurrence.split_once(" at ")?;
    let weekdays = match days {
        "day" => (0..7).collect(),
        "weekday" | "weekdays" => (0..5).collect(),
        "weekend" | "weekends" => BTreeSet::from([5, 6]),
        names => names
            .split(" and ")
            .map(|name| {
                name.trim()
                    .parse::<Weekday>()
                    .ok()
                    .map(|day| day.num_days_from_monday())
            })
            .collect::<Option<BTreeSet<_>>>()?,
    };
    let (hour, minute) = clock(time)?;
    Some(ScheduleTrigger::Weekly {
        weekdays,
        hour,
        minute,
    })
}

fn clock(time: &str) -> Option<(u32, u32)> {
    let (time, meridiem) = if let Some(time) = time.strip_suffix("am") {
        (time.trim_end(), Some(0))
    } else if let Some(time) = time.strip_suffix("pm") {
        (time.trim_end(), Some(12))
    } else {
        (time, None)
    };
    let (hour, minute) = time.split_once(':').unwrap_or((time, "00"));
    if !(1..=2).contains(&hour.len())
        || minute.len() != 2
        || !hour
            .bytes()
            .chain(minute.bytes())
            .all(|byte| byte.is_ascii_digit())
        || (meridiem.is_none() && !time.contains(':'))
    {
        return None;
    }
    let hour = hour.parse::<u32>().ok()?;
    let minute = minute.parse::<u32>().ok()?;
    let hour = match meridiem {
        Some(offset) if (1..=12).contains(&hour) => hour % 12 + offset,
        None if hour < 24 => hour,
        _ => return None,
    };
    (minute < 60).then_some((hour, minute))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_bind_literal_times_and_the_minimal_future_file_scopes() {
        let now = Utc::now();
        let request = parse(
            "Every Monday and Thursday at 8:30 PM, list files in \"/documents/reports\".",
            now,
        )
        .unwrap();
        assert_eq!(
            request.trigger,
            ScheduleTrigger::Weekly {
                weekdays: BTreeSet::from([0, 3]),
                hour: 20,
                minute: 30,
            }
        );
        assert_eq!(request.expires_at, now + Duration::days(30));
        assert_eq!(
            request.resources,
            [ResourceScope {
                root: "/documents/reports".into(),
                effects: BTreeSet::from([Effect::Read]),
            }]
        );
        let request = parse(
            "When the file \"/work/releases, tests/input.txt\" exists, read it.",
            now,
        )
        .unwrap();
        assert_eq!(request.maximum_runs, 1);
        assert_eq!(
            request.instructions,
            "Read \"/work/releases, tests/input.txt\""
        );
        assert_eq!(request.resources.len(), 1);
        assert_eq!(
            request.resources[0].root,
            Path::new("/work/releases, tests")
        );
        let request = parse(
            r#"When file "/work/input\backup.txt" exists, read it."#,
            now,
        )
        .unwrap();
        assert_eq!(request.instructions, r#"Read "/work/input\backup.txt""#);
        assert_eq!(clock("12:00am"), Some((0, 0)));
        assert_eq!(clock("12:00pm"), Some((12, 0)));
        assert_eq!(clock("08:00"), Some((8, 0)));
        for request in [
            "Every Tuesday at 8, read \"/work/report.txt\".",
            "Every Tuesday at 24:30, read \"/work/report.txt\".",
            "When file \"report.txt\" exists, read it.",
            "Every Friday at 19:00, read \"/work/report.txt\" and open Calendar.",
        ] {
            assert!(parse(request, now).is_none(), "{request}");
        }
    }
}
