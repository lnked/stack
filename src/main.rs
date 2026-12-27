mod server;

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
    /// Claim the next available task
    Next(Claim),
    /// Complete a claimed task
    Done {
        id: i64,
        #[command(flatten)]
        owner: Owner,
    },
    /// Return a claimed task to the queue
    Release {
        id: i64,
        #[command(flatten)]
        owner: Owner,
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
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Dependency {
    depends_on: i64,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    project: String,
    #[arg(long)]
    agent: String,
}

#[derive(clap::Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    #[arg(long)]
    agent: String,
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
    let request = match command {
        Command::Add(task) => client.post(format!("{base}/tasks")).json(&task),
        Command::Depend { id, dependency } => client
            .post(format!("{base}/tasks/{id}/dependencies"))
            .json(&dependency),
        Command::List { project } => client
            .get(format!("{base}/tasks"))
            .query(&[("project", project)]),
        Command::Next(claim) => client.post(format!("{base}/next")).json(&claim),
        Command::Done { id, owner } => client.post(format!("{base}/tasks/{id}/done")).json(&owner),
        Command::Release { id, owner } => client
            .post(format!("{base}/tasks/{id}/release"))
            .json(&owner),
        Command::Serve { .. } => unreachable!(),
    };
    let response = request.send().await?;
    if !response.status().is_success() {
        return Err(response.json::<Failure>().await?.error.into());
    }
    if list {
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
        if !task.depends_on.is_empty() {
            println!("       depends on: {:?}", task.depends_on);
        }
        if !task.paths.is_empty() {
            println!("       paths: {:?}", task.paths);
        }
    }
}
