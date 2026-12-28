mod server;
mod skill;
mod update;

use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

#[derive(Parser)]
#[command(version, about = "Local project task queue")]
struct Cli {
    #[arg(long, global=true, default_value_t=7878, value_parser=clap::value_parser!(u16).range(1..))]
    port: u16,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the shared local agent skill
    #[command(subcommand)]
    Skill(skill::Action),
    /// Update the installed CLI and running setup.sh server from main
    Update {
        /// Restart the managed server even if the CLI is already current
        #[arg(long)]
        restart: bool,
    },
    /// Run the local queue server
    Serve {
        #[arg(long, default_value = "stack.db")]
        db: PathBuf,
    },
    /// Enqueue a task
    Add(NewTask),
    /// Make a queued task wait for another task
    Depend {
        id: i64,
        #[command(flatten)]
        dependency: Dependency,
    },
    /// Show tasks in priority order
    List { project: Option<String> },
    /// Remove queued and completed tasks from one project or the entire stack
    Clear {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        project: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Remove a queued or completed task by ID
    Remove { id: i64 },
    /// Claim the next available task
    Next(Claim),
    /// Claim a submitted version for independent review
    ReviewNext(Claim),
    /// Complete a task that does not require review
    Done(OwnedTask),
    /// Return work or a review to its queue
    Release(OwnedTask),
    /// Renew the current lease
    Heartbeat(OwnedTask),
    /// Request review of a new version
    Submit(VersionedTask),
    /// Complete the reviewed version
    Approve(VersionedTask),
    /// Return the reviewed task for changes
    Rework(VersionedTask),
    /// Return an expired lease using the observed expiration time
    Reclaim {
        id: i64,
        #[command(flatten)]
        input: Reclaim,
    },
    /// Change the priority of a queued task
    Priority {
        id: i64,
        #[command(flatten)]
        input: Priority,
    },
    /// Stop new assignments in a project
    Pause(Project),
    /// Enable assignments in a project
    Resume(Project),
    /// Set a global or project concurrency limit (0 removes it)
    Limit(Limit),
    /// List configured pauses and concurrency limits
    Settings,
    /// List task events in commit order
    History {
        project: Option<String>,
        #[arg(long)]
        id: Option<i64>,
    },
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTask {
    project: String,
    title: String,
    #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
    #[serde(default)]
    priority: i64,
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<i64>,
    #[arg(long = "path")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    #[arg(long)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    review: bool,
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordinator: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Dependency {
    depends_on: i64,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    #[arg(required_unless_present = "any", conflicts_with = "any")]
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[arg(long)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    any: bool,
    #[arg(long)]
    agent: String,
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<i64>,
}

#[derive(clap::Args)]
struct OwnedTask {
    id: i64,
    #[command(flatten)]
    owner: Owner,
}

#[derive(clap::Args)]
struct VersionedTask {
    #[command(flatten)]
    task: OwnedTask,
    #[arg(long)]
    version: String,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    #[arg(long)]
    agent: String,
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    lease: Option<String>,
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[group(skip)]
struct Reclaim {
    #[arg(long)]
    agent: String,
    #[arg(long)]
    expires_at: i64,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[group(skip)]
struct Priority {
    #[arg(allow_negative_numbers = true)]
    priority: i64,
    #[arg(long)]
    agent: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    project: String,
    #[arg(long)]
    agent: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limit {
    limit: u32,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    agent: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Removal {
    Id(i64),
    Project(String),
    All(bool),
}

#[derive(Serialize, Deserialize)]
struct RemovalResult {
    removed: usize,
}

#[derive(Serialize, Deserialize)]
struct Task {
    id: i64,
    project: String,
    title: String,
    priority: i64,
    status: String,
    agent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    review: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordinator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lease: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    expired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Failure {
    error: String,
}

type Error = Box<dyn std::error::Error>;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, cli.port);
    let result = match cli.command {
        Command::Skill(action) => skill::run(action, cli.json),
        Command::Update { restart } => update::run(cli.json, restart, addr),
        Command::Serve { db } => server::serve(addr, db).await,
        command => request(addr, command, cli.json).await,
    };
    if let Err(error) = result {
        if cli.json {
            eprintln!("{}", serde_json::json!({"error":error.to_string()}));
        } else {
            eprintln!("stackq: {error}");
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn request(addr: SocketAddrV4, command: Command, json: bool) -> Result<(), Error> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let base = format!("http://{addr}");
    let list = matches!(command, Command::List { .. });
    let removal = matches!(command, Command::Clear { .. } | Command::Remove { .. });
    let metadata = matches!(
        command,
        Command::History { .. }
            | Command::Settings
            | Command::Pause(_)
            | Command::Resume(_)
            | Command::Limit(_)
    );
    let remove = |scope: Removal| client.post(format!("{base}/remove")).json(&scope);
    let owned = |action: &str, t: OwnedTask| {
        client
            .post(format!("{base}/tasks/{}/{action}", t.id))
            .json(&t.owner)
    };
    let versioned = |action: &str, mut t: VersionedTask| {
        t.task.owner.version = Some(t.version);
        owned(action, t.task)
    };
    let request = match command {
        Command::Add(task) => client.post(format!("{base}/tasks")).json(&task),
        Command::Depend { id, dependency } => client
            .post(format!("{base}/tasks/{id}/dependencies"))
            .json(&dependency),
        Command::List { project } => client
            .get(format!("{base}/tasks"))
            .query(&[("project", project)]),
        Command::Clear { project, all } => {
            remove(project.map_or(Removal::All(all), Removal::Project))
        }
        Command::Remove { id } => remove(Removal::Id(id)),
        Command::Next(claim) => client.post(format!("{base}/next")).json(&claim),
        Command::ReviewNext(claim) => client.post(format!("{base}/review-next")).json(&claim),
        Command::Done(t) => owned("done", t),
        Command::Release(t) => owned("release", t),
        Command::Heartbeat(t) => owned("heartbeat", t),
        Command::Submit(t) => versioned("submit", t),
        Command::Approve(t) => versioned("approve", t),
        Command::Rework(t) => versioned("rework", t),
        Command::Reclaim { id, input } => client
            .post(format!("{base}/tasks/{id}/reclaim"))
            .json(&input),
        Command::Priority { id, input } => client
            .post(format!("{base}/tasks/{id}/priority"))
            .json(&input),
        Command::Pause(p) => client.post(format!("{base}/pause")).json(&p),
        Command::Resume(p) => client.post(format!("{base}/resume")).json(&p),
        Command::Limit(l) => client.post(format!("{base}/limit")).json(&l),
        Command::Settings => client.get(format!("{base}/settings")),
        Command::History { project, id } => client
            .get(format!("{base}/history"))
            .query(&[("project", project)])
            .query(&[("id", id)]),
        Command::Skill(_) | Command::Serve { .. } | Command::Update { .. } => unreachable!(),
    };
    let response = request.send().await?;
    if !response.status().is_success() {
        return Err(response.json::<Failure>().await?.error.into());
    }
    if removal {
        let result = response.json::<RemovalResult>().await?;
        if json {
            println!("{}", serde_json::to_string(&result)?);
        } else {
            println!("Removed tasks: {}", result.removed);
        }
    } else if metadata {
        let data = response.json::<serde_json::Value>().await?;
        if json {
            println!("{data}");
        } else {
            println!("{data:#}");
        }
    } else if list {
        let tasks = response.json::<Vec<Task>>().await?;
        if json {
            println!("{}", serde_json::to_string(&tasks)?);
        } else {
            table(&tasks);
        }
    } else {
        let task = response.json::<Option<Task>>().await?;
        if json {
            println!("{}", serde_json::to_string(&task)?);
        } else {
            table(task.as_slice());
        }
    }
    Ok(())
}

fn table(tasks: &[Task]) {
    if tasks.is_empty() {
        println!("No tasks.");
        return;
    }
    println!(
        "{:<6} {:<16} {:>8}  {:<8} {:<14} TITLE",
        "ID", "PROJECT", "PRIORITY", "STATUS", "AGENT"
    );
    for task in tasks {
        println!(
            "{:<6} {:<16} {:>8}  {:<8} {:<14} {}",
            task.id,
            task.project,
            task.priority,
            task.status,
            task.agent.as_deref().unwrap_or("-"),
            task.title
        );
        if let Some(token) = &task.lease {
            println!("       lease: {token}");
        }
        if let Some(until) = task.expires_at {
            println!(
                "       expires_at: {until}{}",
                if task.expired { " (expired)" } else { "" }
            );
        }
        if task.review {
            println!(
                "       coordinator: {}  version: {}  reviewer: {}",
                task.coordinator.as_deref().unwrap_or("-"),
                task.version.as_deref().unwrap_or("-"),
                task.reviewer.as_deref().unwrap_or("-")
            );
        }
        if !task.depends_on.is_empty() {
            println!("       depends on: {:?}", task.depends_on);
        }
        if !task.paths.is_empty() {
            println!("       paths: {:?}", task.paths);
        }
    }
}
