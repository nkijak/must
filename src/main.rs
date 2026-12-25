use std::collections::HashMap;
use std::process::Command;
use std::io::{self, Write};
use clap::Parser as ClapParser;
extern crate pest;
#[macro_use]
extern crate pest_derive;
use pest::Parser;
use pest::iterators::Pairs;
use std::fs;
use std::path::{self, Path};
use std::time::SystemTime;

mod cli;
mod plugin;


#[derive(Parser)]
#[grammar = "mustfile.pest"]
pub struct Pestfile;

#[derive(Debug, Default, Clone)]
struct Task {
    target: String,
    deps: Vec<String>,
    steps: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct ExecutionOutcome {
    ran: bool,
    timestamp: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanDep {
    Task(usize),
    External(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunPlan {
    /// Task indices in deduplicated, left-to-right depth-first post-order.
    order: Vec<usize>,
    /// Resolved dependencies for each task index in `order`.
    deps_by_task: HashMap<usize, Vec<PlanDep>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Visiting,
    Visited,
}

fn build_run_plan(root_idx: usize, all_tasks: &[Task]) -> Result<RunPlan, String> {
    // First rule wins, matching existing lookup behavior.
    let mut index_by_target: HashMap<&str, usize> = HashMap::new();
    for (idx, task) in all_tasks.iter().enumerate() {
        index_by_target.entry(task.target.as_str()).or_insert(idx);
    }

    let mut states: HashMap<usize, VisitState> = HashMap::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut order: Vec<usize> = Vec::new();
    let mut deps_by_task: HashMap<usize, Vec<PlanDep>> = HashMap::new();

    visit_task(
        root_idx,
        all_tasks,
        &index_by_target,
        &mut states,
        &mut stack,
        &mut order,
        &mut deps_by_task,
    )?;

    Ok(RunPlan {
        order,
        deps_by_task,
    })
}

fn visit_task(
    idx: usize,
    all_tasks: &[Task],
    index_by_target: &HashMap<&str, usize>,
    states: &mut HashMap<usize, VisitState>,
    stack: &mut Vec<usize>,
    order: &mut Vec<usize>,
    deps_by_task: &mut HashMap<usize, Vec<PlanDep>>,
) -> Result<(), String> {
    match states.get(&idx) {
        Some(VisitState::Visited) => return Ok(()),
        Some(VisitState::Visiting) => {
            let start = stack.iter().position(|&id| id == idx).unwrap_or(0);
            let mut cycle: Vec<&str> = stack[start..]
                .iter()
                .map(|&id| all_tasks[id].target.as_str())
                .collect();
            cycle.push(all_tasks[idx].target.as_str());
            return Err(format!("Circular dependency detected: {}", cycle.join(" -> ")));
        }
        None => {}
    }

    states.insert(idx, VisitState::Visiting);
    stack.push(idx);

    let mut resolved_deps = Vec::with_capacity(all_tasks[idx].deps.len());
    for dep_name in &all_tasks[idx].deps {
        if let Some(&dep_idx) = index_by_target.get(dep_name.as_str()) {
            resolved_deps.push(PlanDep::Task(dep_idx));
            visit_task(
                dep_idx,
                all_tasks,
                index_by_target,
                states,
                stack,
                order,
                deps_by_task,
            )?;
        } else {
            resolved_deps.push(PlanDep::External(dep_name.clone()));
        }
    }

    deps_by_task.insert(idx, resolved_deps);
    stack.pop();
    states.insert(idx, VisitState::Visited);
    order.push(idx);

    Ok(())
}

fn execute_task(target: &str, all_tasks: &[Task]) -> Result<(), String> {
    let cwd = std::env::current_dir()
        .map_err(|e| format!("Failed to determine current directory: {}", e))?;
    execute_task_in(target, all_tasks, &cwd).map(|_| ())
}

fn execute_task_in(
    target: &str,
    all_tasks: &[Task],
    cwd: &Path,
) -> Result<ExecutionOutcome, String> {
    let root_idx = all_tasks
        .iter()
        .position(|t| t.target == target)
        .ok_or_else(|| format!("Target '{}' not found", target))?;

    let plan = build_run_plan(root_idx, all_tasks)?;
    let mut outcomes: HashMap<usize, ExecutionOutcome> = HashMap::new();

    for &idx in &plan.order {
        let task = &all_tasks[idx];
        if idx != root_idx {
            println!("Checking dependency: {}", task.target);
        }

        let mut max_dep_ts: Option<SystemTime> = None;
        let mut any_phony_dep_ran = false;

        if let Some(deps) = plan.deps_by_task.get(&idx) {
            for dep in deps {
                match dep {
                    PlanDep::Task(dep_idx) => {
                        let outcome = outcomes[dep_idx];
                        if outcome.ran && outcome.timestamp.is_none() {
                            any_phony_dep_ran = true;
                        }
                        if let Some(ts) = outcome.timestamp {
                            max_dep_ts = Some(match max_dep_ts {
                                Some(current) if current >= ts => current,
                                _ => ts,
                            });
                        }
                    }
                    PlanDep::External(dep_name) => {
                        if let Some(ts) = plugin::resolve_timestamp(dep_name, cwd)? {
                            max_dep_ts = Some(match max_dep_ts {
                                Some(current) if current >= ts => current,
                                _ => ts,
                            });
                        } else {
                            return Err(format!("Dependency '{}' not found", dep_name));
                        }
                    }
                }
            }
        }

        let outcome = run_single_task(task, max_dep_ts, any_phony_dep_ran, cwd)?;
        outcomes.insert(idx, outcome);
    }

    Ok(outcomes[&root_idx])
}

fn run_single_task(
    task: &Task,
    max_dep_ts: Option<SystemTime>,
    any_phony_dep_ran: bool,
    cwd: &Path,
) -> Result<ExecutionOutcome, String> {
    let is_plugin_target = plugin::parse_plugin_uri(&task.target).is_some();
    let target_ts = plugin::resolve_timestamp(&task.target, cwd)?;

    // Run if the target is missing/phony, a phony dependency ran, or any dependency is newer.
    let needs_rebuild = match target_ts {
        None => true,
        Some(t_ts) => any_phony_dep_ran || max_dep_ts.map_or(false, |d_ts| d_ts > t_ts),
    };

    if !needs_rebuild {
        println!("Target '{}' is up to date, skipping", task.target);
        return Ok(ExecutionOutcome {
            ran: false,
            timestamp: target_ts,
        });
    }

    // Execute the task steps
    for step in &task.steps {
        println!("{}", step);
        let result = Command::new("sh")
            .arg("-c")
            .arg(step)
            .current_dir(cwd)
            .output()
            .map_err(|e| format!("Failed to execute command: {}", e))?;

        io::stdout().write_all(&result.stdout).unwrap();
        io::stderr().write_all(&result.stderr).unwrap();

        if !result.status.success() {
            return Err(format!(
                "Command failed with exit code: {}",
                result.status.code().unwrap_or(-1)
            ));
        }
    }

    let updated_ts = if is_plugin_target || !task.steps.is_empty() {
        plugin::resolve_timestamp(&task.target, cwd)?
    } else {
        target_ts
    };

    Ok(ExecutionOutcome {
        ran: true,
        timestamp: updated_ts,
    })
}

fn build_task(taskentries: Pairs<Rule>) -> Task {
    let mut task = Task {
        target: String::from(""),
        deps: vec![],
        steps: vec![],
    };
    for entry in taskentries {
        match entry.as_rule() {
            Rule::target    => task.target=entry.as_str().into(),
            Rule::dependent => task.deps.push(entry.into_inner().next().unwrap().as_str().into()),
            Rule::action    => task.steps.push(entry.as_str().trim().into()),
            _ => unreachable!()
        }
    }
    task
}

fn find_mustfile() -> Option<&'static str> {
    if path::Path::new("mustfile").exists() {
        Some("mustfile")
    } else if path::Path::new("Makefile").exists() {
        Some("Makefile")
    } else if path::Path::new("makefile").exists() {
        Some("makefile")
    } else {
        None
    }
}

fn parse_tasks(mustfile: Pairs<Rule>) -> Vec<Task> {
    mustfile
        .map_while(|entry| match entry.as_rule() {
            Rule::task => Some(build_task(entry.into_inner())),
            Rule::EOI => None,
            _ => unreachable!(),
        })
        .collect()
}

fn collect_referenced_schemes(tasks: &[Task]) -> std::collections::BTreeSet<String> {
    let mut schemes = std::collections::BTreeSet::new();
    for task in tasks {
        if let Some((scheme, _)) = plugin::parse_plugin_uri(&task.target) {
            schemes.insert(scheme.to_string());
        }
        for dep in &task.deps {
            if let Some((scheme, _)) = plugin::parse_plugin_uri(dep) {
                schemes.insert(scheme.to_string());
            }
        }
    }
    schemes
}

/// .
///
/// # Panics
///
/// Panics if .
fn main() {
    let args = cli::Args::parse();

    if args.plugins {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        let mut seen = std::collections::BTreeSet::new();

        for scan in plugin::scan_plugin_dirs(&cwd) {
            if scan.plugins.is_empty() {
                match scan.location {
                    plugin::PluginLocation::Dir(dir) => {
                        println!("no plugins found {}", dir.display());
                    }
                    plugin::PluginLocation::Path => {
                        println!("no plugins found on PATH");
                    }
                }
            } else {
                for (scheme, path) in scan.plugins {
                    if seen.insert(scheme.clone()) {
                        println!("{}: {}", scheme, path.display());
                    } else {
                        println!("{}: {} (shadowed)", scheme, path.display());
                    }
                }
            }
        }

        if let Some(filename) = find_mustfile() {
            if let Ok(unparsed) = fs::read_to_string(filename) {
                if let Ok(parsed) = Pestfile::parse(Rule::must, &unparsed) {
                    let tasks = parse_tasks(parsed);
                    for scheme in collect_referenced_schemes(&tasks) {
                        if !seen.contains(&scheme) {
                            println!("{}: not found", scheme);
                        }
                    }
                }
            }
        }

        return;
    }

    let filename = find_mustfile().expect("no mustfile, Makefile, or makefile");
    let unparsedfile = fs::read_to_string(filename).expect("couldnt read");
    let mustfile = Pestfile::parse(Rule::must, &unparsedfile)
        .expect("unsucessful parse");

    if args.targets {
        for entry in mustfile {
            match entry.as_rule() {
                Rule::task => {
                    println!("{}", entry.into_inner().next().unwrap().as_str());
                }
                _ => ()
            }
        }
    } else {
        let tasks = parse_tasks(mustfile);

        let task = match &args.command {
            Some(command) => tasks.iter().find(|t| &t.target == command),
            None => tasks.first()
        };

        if let Some(task) = task {
            if let Err(e) = execute_task(&task.target, &tasks) {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        } else {
            println!("must: *** No rule to make target `{}'. Stop", args.command.as_ref().unwrap());
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_target() {
        let testfile = fs::read_to_string("tests/fixtures/single.must").expect("couldnt find test file");
        let mut file = Pestfile::parse(Rule::must, &testfile)
            .expect("unsuccessful parse");

        let task = file.next().unwrap();
        assert_eq!(task.as_rule(), Rule::task);
        assert_eq!(file.next().expect("premature end").as_rule(), Rule::EOI)
    }

    #[test]
    fn parses_multiple_targets() {
        let testfile = fs::read_to_string("tests/fixtures/multiple.must").expect("couldnt find test file");
        let mut file = Pestfile::parse(Rule::must, &testfile)
            .expect("unsuccessful parse");

        let task = file.next().unwrap();
        assert_eq!(task.as_rule(), Rule::task);
        assert_eq!(file.next().expect("task not found").as_rule(), Rule::task);
        assert_eq!(file.next().unwrap().as_rule(), Rule::EOI);
        assert!(file.next().is_none());
    }

    #[test]
    fn build_task_works() {
        let testfile = fs::read_to_string("tests/fixtures/multiple.must").expect("couldnt find test file");
        let mut file = Pestfile::parse(Rule::must, &testfile)
            .expect("unsuccessful parse");

        // target1: dep1
            // step one
            // step two
        let task = file.next().unwrap();
        let actual = build_task(task.into_inner());
        assert_eq!(actual.target, String::from("target1"));
        assert_eq!(actual.deps, vec![String::from("dep1")]);
        assert_eq!(actual.steps, vec![String::from("step one"), String::from("step two")]);
    }

    #[test]
    fn failing_command_returns_error() {
        let testfile = fs::read_to_string("tests/fixtures/failing_command.must").expect("couldnt find test file");
        let mut file = Pestfile::parse(Rule::must, &testfile)
            .expect("unsuccessful parse");

        let task = file.next().unwrap();
        let task = build_task(task.into_inner());
        let result = execute_task(&task.target, std::slice::from_ref(&task));
        assert!(result.is_err());
        let error = result.unwrap_err();
        assert!(error.contains("Command failed with exit code: 1"));
    }

    #[test]
    fn executes_dependencies_in_order() {
        let testfile = fs::read_to_string("tests/fixtures/dependencies.must").expect("couldnt find test file");
        let file = Pestfile::parse(Rule::must, &testfile)
            .expect("unsuccessful parse");

        let tasks: Vec<Task> = file.map_while(|entry| -> Option<Task> {
            match entry.as_rule() {
                Rule::task => {
                    let task = entry.into_inner();
                    Some(build_task(task))
                },
                Rule::EOI => None,
                _ => unreachable!()
            }
        }).collect();

        let main_task = tasks.iter().find(|t| t.target == "main").unwrap();
        let result = execute_task(&main_task.target, &tasks);
        assert!(result.is_ok());
    }

    #[test]
    fn parses_comments() {
        let testfile = fs::read_to_string("tests/fixtures/comments.must").expect("couldnt find test file");
        let file = Pestfile::parse(Rule::must, &testfile)
            .expect("unsuccessful parse");

        let tasks: Vec<Task> = file.map_while(|entry| -> Option<Task> {
            match entry.as_rule() {
                Rule::task => {
                    let task = entry.into_inner();
                    Some(build_task(task))
                },
                Rule::EOI => None,
                _ => unreachable!()
            }
        }).collect();

        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].target, "target1");
        assert_eq!(tasks[0].deps, vec!["dep1".to_string()]);
        assert_eq!(tasks[0].steps, vec!["echo \"hello world\"".to_string(), "echo hello world".to_string()]);
        assert_eq!(tasks[1].target, "target2");
        assert_eq!(tasks[1].deps, Vec::<String>::new());
        assert_eq!(tasks[1].steps, vec!["echo \"test\"".to_string(), "echo test".to_string()]);
    }

    #[test]
    fn parses_multiline_action() {
        let testfile = fs::read_to_string("tests/fixtures/multiline.must").expect("couldnt find test file");
        let file = Pestfile::parse(Rule::must, &testfile)
            .expect("unsuccessful parse");

        let mut file = file;
        let task = file.next().unwrap();
        let task = build_task(task.into_inner());
        assert_eq!(task.steps.len(), 1);
        assert!(task.steps[0].contains("echo \\"));
        assert!(task.steps[0].contains("\"hello world\""));
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "must-test-{}-{}-{}",
                label,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("failed to create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_executable(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create parent dir");
        }
        fs::write(path, content).expect("failed to write executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn parses_plugin_uri_targets_and_dependencies() {
        let testfile =
            fs::read_to_string("tests/fixtures/plugins.must").expect("couldnt find test file");
        let file = Pestfile::parse(Rule::must, &testfile).expect("unsuccessful parse");

        let tasks: Vec<Task> = file
            .map_while(|entry| match entry.as_rule() {
                Rule::task => Some(build_task(entry.into_inner())),
                Rule::EOI => None,
                _ => unreachable!(),
            })
            .collect();

        assert_eq!(tasks.len(), 6);
        assert_eq!(tasks[0].target, "docker://myapp:latest");
        assert_eq!(tasks[0].deps, vec!["Dockerfile", "src/"]);

        assert_eq!(tasks[1].target, "docker://localhost:5000/org/app:v1.2");
        assert_eq!(tasks[1].deps, vec!["src/main.rs"]);

        assert_eq!(tasks[2].target, "oci://ghcr.io/nkijak/myapp:v1.2");
        assert_eq!(tasks[2].deps, vec!["docker://myapp:latest"]);
        assert_eq!(tasks[2].steps.len(), 2);

        assert_eq!(tasks[3].target, "docker://base:latest");
        assert!(tasks[3].deps.is_empty());

        assert_eq!(tasks[4].target, "docker://opt:latest?platform=linux/amd64");
        assert!(tasks[4].deps.is_empty());

        assert_eq!(tasks[5].target, "test");
        assert_eq!(
            tasks[5].deps,
            vec!["docker://myapp:latest", "docker://base:latest"]
        );
    }

    #[test]
    fn parses_plugin_uris_correctly() {
        assert_eq!(
            plugin::parse_plugin_uri("docker://myapp:latest"),
            Some(("docker", "myapp:latest"))
        );
        assert_eq!(
            plugin::parse_plugin_uri("oci://ghcr.io/nkijak/app:v1.2"),
            Some(("oci", "ghcr.io/nkijak/app:v1.2"))
        );
        assert_eq!(
            plugin::parse_plugin_uri("docker+remote://localhost:5000/app:dev"),
            Some(("docker+remote", "localhost:5000/app:dev"))
        );

        assert_eq!(plugin::parse_plugin_uri("docker/myapp"), None);
        assert_eq!(plugin::parse_plugin_uri("src/main.rs"), None);
        assert_eq!(plugin::parse_plugin_uri("target1"), None);
        assert_eq!(plugin::parse_plugin_uri("://missing-scheme"), None);
        assert_eq!(plugin::parse_plugin_uri("docker://"), None);
        assert_eq!(plugin::parse_plugin_uri("1bad://resource"), None);
    }

    #[test]
    fn parses_unix_and_rfc3339_timestamps() {
        use std::time::{Duration, UNIX_EPOCH};

        assert_eq!(
            plugin::parse_timestamp("1766594400").unwrap(),
            UNIX_EPOCH + Duration::from_secs(1_766_594_400)
        );
        assert_eq!(
            plugin::parse_timestamp("1766594400.25").unwrap(),
            UNIX_EPOCH + Duration::new(1_766_594_400, 250_000_000)
        );
        assert_eq!(
            plugin::parse_timestamp("-10").unwrap(),
            UNIX_EPOCH - Duration::from_secs(10)
        );

        // RFC 3339 UTC with nanoseconds (Docker's {{.Created}} format)
        let utc = plugin::parse_timestamp("2026-12-24T16:40:00.123456789Z").unwrap();
        let offset = plugin::parse_timestamp("2026-12-24T08:40:00.123456789-08:00").unwrap();
        assert_eq!(utc, offset);

        let plus_one = plugin::parse_timestamp("2026-12-24T17:40:00.123456789+01:00").unwrap();
        assert_eq!(utc, plus_one);

        // Leap day valid, non-existent day rejected
        assert!(plugin::parse_timestamp("2024-02-29T00:00:00Z").is_ok());
        assert!(plugin::parse_timestamp("2024-02-30T00:00:00Z").is_err());
        assert!(plugin::parse_timestamp("2026-12-24T16:40:00").is_err());
        assert!(plugin::parse_timestamp("not-a-timestamp").is_err());
    }

    #[test]
    fn resolves_plugins_in_priority_order() {
        let tmp = TempDir::new("resolve");
        let cwd = tmp.path().join("repo");
        let cfg = tmp.path().join("cfg");
        let path_dir = tmp.path().join("bin");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let local_plugin = cwd.join(".must/plugins/must-docker");
        let user_plugin = cfg.join("must-docker");
        let path_plugin = path_dir.join("must-docker");

        // Non-executable file should be skipped
        fs::create_dir_all(local_plugin.parent().unwrap()).unwrap();
        fs::write(&local_plugin, "#!/bin/sh\n").unwrap();

        let path_env = std::ffi::OsStr::new(&path_dir);

        // Nothing executable yet
        assert_eq!(
            plugin::find_plugin_in("docker", &cwd, Some(&cfg), Some(path_env)),
            None
        );

        // Falls back to PATH
        write_executable(&path_plugin, "#!/bin/sh\n");
        assert_eq!(
            plugin::find_plugin_in("docker", &cwd, Some(&cfg), Some(path_env)),
            Some(path_plugin.clone())
        );

        // User config overrides PATH
        write_executable(&user_plugin, "#!/bin/sh\n");
        assert_eq!(
            plugin::find_plugin_in("docker", &cwd, Some(&cfg), Some(path_env)),
            Some(user_plugin)
        );

        // Repo-local overrides user config and PATH
        write_executable(&local_plugin, "#!/bin/sh\n");
        assert_eq!(
            plugin::find_plugin_in("docker", &cwd, Some(&cfg), Some(path_env)),
            Some(local_plugin)
        );
    }

    #[test]
    fn plugin_contract_handles_timestamp_missing_error_and_bad_output() {
        let tmp = TempDir::new("contract");
        let script = tmp.path().join("must-docker");

        // Exit 0 + timestamp
        write_executable(
            &script,
            "#!/bin/sh\necho '2026-12-24T16:40:00Z'\n",
        );
        let ts = plugin::query_plugin_at(&script, "docker", "myapp:latest", tmp.path())
            .unwrap()
            .expect("expected timestamp");
        assert_eq!(
            ts,
            plugin::parse_timestamp("2026-12-24T16:40:00Z").unwrap()
        );

        // Exit 0 + empty stdout => missing (None)
        write_executable(&script, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            plugin::query_plugin_at(&script, "docker", "missing:latest", tmp.path()).unwrap(),
            None
        );

        // Non-zero exit => error with stderr
        write_executable(
            &script,
            "#!/bin/sh\necho 'docker daemon unreachable' >&2\nexit 1\n",
        );
        let err =
            plugin::query_plugin_at(&script, "docker", "myapp:latest", tmp.path()).unwrap_err();
        assert!(err.contains("docker daemon unreachable"), "got: {}", err);

        // Invalid stdout => error
        write_executable(&script, "#!/bin/sh\necho 'garbage'\n");
        let err =
            plugin::query_plugin_at(&script, "docker", "myapp:latest", tmp.path()).unwrap_err();
        assert!(err.contains("invalid timestamp"), "got: {}", err);
    }

    #[test]
    fn builds_and_skips_docker_and_oci_targets_by_timestamp() {
        let tmp = TempDir::new("pipeline");
        let cwd = tmp.path();

        fs::write(cwd.join("Dockerfile"), "FROM scratch\n").unwrap();
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::write(cwd.join("src/main.rs"), "fn main() {}\n").unwrap();

        // Store fake plugin state in .state/<scheme>_<sanitized_ref>
        fs::create_dir_all(cwd.join(".state")).unwrap();

        let plugin_script = r#"#!/bin/sh
scheme="$1"
ref="$2"
key=$(echo "${scheme}_${ref}" | tr '/:' '__')
file=".state/$key"
if [ -f "$file" ]; then
    cat "$file"
fi
"#;
        write_executable(&cwd.join(".must/plugins/must-docker"), plugin_script);
        write_executable(&cwd.join(".must/plugins/must-oci"), plugin_script);

        let mustfile = r#"
docker://myapp:latest: Dockerfile src/
    echo build >> build.log
    cp .state/next_ts .state/docker_myapp_latest

oci://ghcr.io/nkijak/myapp:v1: docker://myapp:latest
    echo push >> push.log
    cp .state/docker_myapp_latest .state/oci_ghcr.io_nkijak_myapp_v1
"#;
        let parsed = Pestfile::parse(Rule::must, mustfile).expect("parse failed");
        let tasks: Vec<Task> = parsed
            .map_while(|entry| match entry.as_rule() {
                Rule::task => Some(build_task(entry.into_inner())),
                Rule::EOI => None,
                _ => unreachable!(),
            })
            .collect();
        let oci_task = tasks
            .iter()
            .find(|t| t.target == "oci://ghcr.io/nkijak/myapp:v1")
            .unwrap();

        // 1. Both missing -> builds (ts=4102444800) and pushes
        fs::write(cwd.join(".state/next_ts"), "4102444800\n").unwrap();
        let outcome = execute_task_in(&oci_task.target, &tasks, cwd).unwrap();
        assert!(outcome.ran);
        assert_eq!(fs::read_to_string(cwd.join("build.log")).unwrap(), "build\n");
        assert_eq!(fs::read_to_string(cwd.join("push.log")).unwrap(), "push\n");

        // 2. Both fresh (local == remote, local > file mtimes) -> skips both
        let outcome = execute_task_in(&oci_task.target, &tasks, cwd).unwrap();
        assert!(!outcome.ran);
        assert_eq!(fs::read_to_string(cwd.join("build.log")).unwrap(), "build\n");
        assert_eq!(fs::read_to_string(cwd.join("push.log")).unwrap(), "push\n");

        // 3. Stale local image rebuilt with identical timestamp (cache hit) -> build runs, push skipped
        fs::write(cwd.join(".state/docker_myapp_latest"), "1000\n").unwrap();
        let outcome = execute_task_in(&oci_task.target, &tasks, cwd).unwrap();
        assert!(!outcome.ran);
        assert_eq!(
            fs::read_to_string(cwd.join("build.log")).unwrap(),
            "build\nbuild\n"
        );
        assert_eq!(fs::read_to_string(cwd.join("push.log")).unwrap(), "push\n");

        // 4. Stale local image rebuilt with newer timestamp (4102444900) -> builds and pushes
        fs::write(cwd.join(".state/docker_myapp_latest"), "1000\n").unwrap();
        fs::write(cwd.join(".state/next_ts"), "4102444900\n").unwrap();
        let outcome = execute_task_in(&oci_task.target, &tasks, cwd).unwrap();
        assert!(outcome.ran);
        assert_eq!(
            fs::read_to_string(cwd.join("build.log")).unwrap(),
            "build\nbuild\nbuild\n"
        );
        assert_eq!(
            fs::read_to_string(cwd.join("push.log")).unwrap(),
            "push\npush\n"
        );

        // 5. Local image newer than remote -> skips build, runs push
        fs::write(cwd.join(".state/oci_ghcr.io_nkijak_myapp_v1"), "4102444850\n").unwrap();
        let outcome = execute_task_in(&oci_task.target, &tasks, cwd).unwrap();
        assert!(outcome.ran);
        assert_eq!(
            fs::read_to_string(cwd.join("build.log")).unwrap(),
            "build\nbuild\nbuild\n"
        );
        assert_eq!(
            fs::read_to_string(cwd.join("push.log")).unwrap(),
            "push\npush\npush\n"
        );
    }

    #[test]
    fn errors_when_plugin_missing_or_dependency_not_found() {
        let tmp = TempDir::new("missing");
        let cwd = tmp.path();

        // Missing plugin executable
        let task = Task {
            target: "nosuchscheme://item:1".into(),
            deps: vec![],
            steps: vec!["echo should not run".into()],
        };
        let err = execute_task_in(&task.target, std::slice::from_ref(&task), cwd).unwrap_err();
        assert!(err.contains("must-nosuchscheme"), "got: {}", err);

        // Installed plugin reports dependency missing and no rule exists for it
        write_executable(&cwd.join(".must/plugins/must-docker"), "#!/bin/sh\nexit 0\n");
        let task = Task {
            target: "run".into(),
            deps: vec!["docker://absent:latest".into()],
            steps: vec!["echo should not run".into()],
        };
        let err = execute_task_in(&task.target, std::slice::from_ref(&task), cwd).unwrap_err();
        assert!(
            err.contains("Dependency 'docker://absent:latest' not found"),
            "got: {}",
            err
        );
    }

    #[test]
    fn directory_timestamp_uses_newest_nested_file() {
        let tmp = TempDir::new("dirtime");
        let dir = tmp.path().join("src");
        let nested = dir.join("sub");
        fs::create_dir_all(&nested).unwrap();

        let old_file = dir.join("old.rs");
        fs::write(&old_file, "// old\n").unwrap();
        let old_ts = plugin::path_timestamp(&old_file).unwrap().unwrap();

        let new_file = nested.join("new.rs");
        // Ensure a strictly newer mtime on filesystems with coarse granularity
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&new_file, "// new\n").unwrap();
        let new_ts = plugin::path_timestamp(&new_file).unwrap().unwrap();

        let dir_ts = plugin::path_timestamp(&dir).unwrap().unwrap();
        assert!(new_ts >= old_ts);
        assert_eq!(dir_ts, new_ts);
    }

    #[test]
    fn lists_plugins_in_priority_order_and_skips_invalid_entries() {
        let tmp = TempDir::new("listplugins");
        let cwd = tmp.path().join("repo");
        let cfg = tmp.path().join("cfg");
        let path_dir = tmp.path().join("bin");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        // Repo-local overrides config and PATH
        let local_docker = cwd.join(".must/plugins/must-docker");
        write_executable(&local_docker, "#!/bin/sh\n");
        write_executable(&cfg.join("must-docker"), "#!/bin/sh\n");
        write_executable(&path_dir.join("must-docker"), "#!/bin/sh\n");

        // Config overrides PATH
        let cfg_s3 = cfg.join("must-s3");
        write_executable(&cfg_s3, "#!/bin/sh\n");
        write_executable(&path_dir.join("must-s3"), "#!/bin/sh\n");

        // Only on PATH
        let path_oci = path_dir.join("must-oci");
        write_executable(&path_oci, "#!/bin/sh\n");

        // Ignored entries: non-executable, directory, empty scheme, invalid scheme, wrong prefix
        fs::write(path_dir.join("must-noexec"), "#!/bin/sh\n").unwrap();
        fs::create_dir_all(path_dir.join("must-adir")).unwrap();
        write_executable(&path_dir.join("must-"), "#!/bin/sh\n");
        write_executable(&path_dir.join("must-1bad"), "#!/bin/sh\n");
        write_executable(&path_dir.join("other-tool"), "#!/bin/sh\n");

        let found = plugin::list_plugins_in(&cwd, Some(&cfg), Some(path_dir.as_os_str()));
        let entries: Vec<(&str, &Path)> = found
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_path()))
            .collect();

        assert_eq!(
            entries,
            vec![
                ("docker", local_docker.as_path()),
                ("oci", path_oci.as_path()),
                ("s3", cfg_s3.as_path()),
            ]
        );
    }

    #[test]
    fn collects_unique_referenced_schemes_from_targets_and_deps() {
        let testfile =
            fs::read_to_string("tests/fixtures/plugins.must").expect("couldnt find test file");
        let parsed = Pestfile::parse(Rule::must, &testfile).expect("unsuccessful parse");
        let tasks = parse_tasks(parsed);

        let schemes: Vec<String> = collect_referenced_schemes(&tasks).into_iter().collect();
        assert_eq!(schemes, vec!["docker".to_string(), "oci".to_string()]);
    }

    #[test]
    fn builds_run_plan_for_diamond_dependencies_without_duplicates() {
        let testfile =
            fs::read_to_string("tests/fixtures/dependencies.must").expect("couldnt find test file");
        let parsed = Pestfile::parse(Rule::must, &testfile).expect("unsuccessful parse");
        let tasks = parse_tasks(parsed);
        let root_idx = tasks.iter().position(|t| t.target == "main").unwrap();

        let plan = build_run_plan(root_idx, &tasks).unwrap();
        let ordered_names: Vec<&str> = plan
            .order
            .iter()
            .map(|&idx| tasks[idx].target.as_str())
            .collect();
        assert_eq!(ordered_names, vec!["dep1", "dep2", "main"]);
    }

    #[test]
    fn executes_diamond_dependency_once_in_order() {
        let tmp = TempDir::new("diamond");
        let cwd = tmp.path();
        let mustfile = r#"
dep1:
    echo dep1 >> order.log

dep2: dep1
    echo dep2 >> order.log

main: dep1 dep2
    echo main >> order.log
"#;
        let parsed = Pestfile::parse(Rule::must, mustfile).expect("parse failed");
        let tasks = parse_tasks(parsed);

        execute_task_in("main", &tasks, cwd).unwrap();
        assert_eq!(
            fs::read_to_string(cwd.join("order.log")).unwrap(),
            "dep1\ndep2\nmain\n"
        );
    }

    #[test]
    fn executes_multi_branch_dependencies_left_to_right_post_order() {
        let tmp = TempDir::new("multibranch");
        let cwd = tmp.path();
        let mustfile = r#"
a1:
    echo a1 >> order.log

a: a1
    echo a >> order.log

b1:
    echo b1 >> order.log

b: b1
    echo b >> order.log

root: a b
    echo root >> order.log
"#;
        let parsed = Pestfile::parse(Rule::must, mustfile).expect("parse failed");
        let tasks = parse_tasks(parsed);

        let root_idx = tasks.iter().position(|t| t.target == "root").unwrap();
        let plan = build_run_plan(root_idx, &tasks).unwrap();
        let ordered_names: Vec<&str> = plan
            .order
            .iter()
            .map(|&idx| tasks[idx].target.as_str())
            .collect();
        assert_eq!(ordered_names, vec!["a1", "a", "b1", "b", "root"]);

        execute_task_in("root", &tasks, cwd).unwrap();
        assert_eq!(
            fs::read_to_string(cwd.join("order.log")).unwrap(),
            "a1\na\nb1\nb\nroot\n"
        );
    }

    #[test]
    fn detects_direct_and_indirect_circular_dependencies_before_running() {
        let tmp = TempDir::new("cycles");
        let cwd = tmp.path();

        // Direct self-cycle
        let self_cycle = r#"
a: a
    echo should_not_run >> ran.log
"#;
        let tasks = parse_tasks(Pestfile::parse(Rule::must, self_cycle).unwrap());
        let err = execute_task_in("a", &tasks, cwd).unwrap_err();
        assert!(
            err.contains("Circular dependency detected: a -> a"),
            "got: {}",
            err
        );
        assert!(!cwd.join("ran.log").exists());

        // Indirect cycle with a valid earlier sibling that must NOT run
        let indirect_cycle = r#"
ok:
    echo ok >> ran.log

root: ok a
    echo root >> ran.log

a: b
    echo a >> ran.log

b: c
    echo b >> ran.log

c: a
    echo c >> ran.log
"#;
        let tasks = parse_tasks(Pestfile::parse(Rule::must, indirect_cycle).unwrap());
        let err = execute_task_in("root", &tasks, cwd).unwrap_err();
        assert!(
            err.contains("Circular dependency detected: a -> b -> c -> a"),
            "got: {}",
            err
        );
        assert!(!cwd.join("ran.log").exists());
    }

    #[test]
    fn ignores_cycles_unreachable_from_requested_target() {
        let tmp = TempDir::new("unreachablecycle");
        let cwd = tmp.path();
        let mustfile = r#"
ok:
    echo ok >> ran.log

bad_a: bad_b
    echo bad_a >> ran.log

bad_b: bad_a
    echo bad_b >> ran.log
"#;
        let tasks = parse_tasks(Pestfile::parse(Rule::must, mustfile).unwrap());
        execute_task_in("ok", &tasks, cwd).unwrap();
        assert_eq!(fs::read_to_string(cwd.join("ran.log")).unwrap(), "ok\n");
    }

    #[test]
    fn records_external_dependencies_in_run_plan() {
        let testfile =
            fs::read_to_string("tests/fixtures/plugins.must").expect("couldnt find test file");
        let tasks = parse_tasks(Pestfile::parse(Rule::must, &testfile).unwrap());
        let oci_idx = tasks
            .iter()
            .position(|t| t.target == "oci://ghcr.io/nkijak/myapp:v1.2")
            .unwrap();
        let docker_idx = tasks
            .iter()
            .position(|t| t.target == "docker://myapp:latest")
            .unwrap();

        let plan = build_run_plan(oci_idx, &tasks).unwrap();
        assert_eq!(plan.order, vec![docker_idx, oci_idx]);
        assert_eq!(
            plan.deps_by_task.get(&oci_idx).unwrap(),
            &vec![PlanDep::Task(docker_idx)]
        );
        assert_eq!(
            plan.deps_by_task.get(&docker_idx).unwrap(),
            &vec![
                PlanDep::External("Dockerfile".to_string()),
                PlanDep::External("src/".to_string()),
            ]
        );
    }
}
