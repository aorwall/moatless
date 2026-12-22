//! `moat tasks resize` and `moat tasks resources`.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use moatless_api_client::WithRaw;
use moatless_api_schemas::sandbox::{
    ResizeCeiling, ResizeCeilingBound, ResizeErrorBody, ResizeRequest, ResizeResponse, SandboxSize,
};
use moatless_workspace_types::workspace::{Cpu, Memory};

use super::sandbox::{SandboxOperation, take_pod_down_if};
use crate::client::{ClientError, MoatClient};
use crate::config::Config;

/// What `moat tasks resize` was asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ResizeArgs {
    pub cpu: Option<String>,
    pub memory: Option<String>,
    pub storage: Option<String>,
    pub docker: bool,
    pub yes: bool,
}

impl ResizeArgs {
    fn is_empty(&self) -> bool {
        self.cpu.is_none() && self.memory.is_none() && self.storage.is_none() && !self.docker
    }
}

/// Why the request needs a rebuild before it is sent: `--storage`, `--docker`,
/// or a CPU or memory limit below the current one. `None` when it may apply in
/// place.
fn rebuild_reason(args: &ResizeArgs, current: &SandboxSize) -> Option<&'static str> {
    if args.storage.is_some() {
        return Some("`--storage` rebuilds the sandbox");
    }
    if args.docker {
        return Some("`--docker` rebuilds the sandbox");
    }
    let below = |asked: Option<&String>, now: Option<&String>, by: fn(&str) -> Option<u64>| matches!((asked.and_then(|a| by(a)), now.and_then(|n| by(n))), (Some(a), Some(n)) if a < n);
    let cpu = |raw: &str| raw.parse::<Cpu>().ok().map(|c| c.millicores());
    let memory = |raw: &str| raw.parse::<Memory>().ok().map(|m| m.bytes());
    if below(args.cpu.as_ref(), current.cpu_limit.as_ref(), cpu)
        || below(args.memory.as_ref(), current.memory_limit.as_ref(), memory)
    {
        return Some("a lower limit rebuilds the sandbox");
    }
    None
}

/// The command the caller runs to allow a rebuild.
fn with_yes(task_id: &str, args: &ResizeArgs) -> String {
    let mut command = format!("moat tasks resize {task_id}");
    for (flag, value) in [
        ("--cpu", &args.cpu),
        ("--memory", &args.memory),
        ("--storage", &args.storage),
    ] {
        if let Some(value) = value {
            command.push(' ');
            command.push_str(flag);
            command.push(' ');
            command.push_str(value);
        }
    }
    if args.docker {
        command.push_str(" --docker");
    }
    command.push_str(" --yes");
    command
}

pub(super) async fn resize(
    client: &MoatClient,
    config: &Config,
    task_id: &str,
    args: ResizeArgs,
) -> Result<(), ClientError> {
    if args.is_empty() {
        return Err(ClientError::Other(
            "name at least one of --cpu, --memory, --storage or --docker".to_string(),
        ));
    }
    if !args.yes {
        let current = client
            .api()
            .sandbox_resources(task_id)
            .await?
            .into_inner()
            .current;
        if let Some(reason) = rebuild_reason(&args, &current) {
            return Err(ClientError::Other(format!(
                "{reason}, which ends the current turn when it is your own sandbox. \
                 Run `{}` to do it.",
                with_yes(task_id, &args)
            )));
        }
    }
    let request = ResizeRequest {
        cpu: args.cpu.clone(),
        memory: args.memory.clone(),
        storage: args.storage.clone(),
        docker: args.docker.then_some(true),
        allow_rebuild: args.yes,
    };
    let answer = if args.yes {
        take_pod_down_if(
            client,
            config,
            task_id,
            true,
            SandboxOperation::Resize,
            || client.api().resize_sandbox(task_id, &request),
            |answer: &WithRaw<ResizeResponse>| answer.method == "rebuild",
        )
        .await
    } else {
        client
            .api()
            .resize_sandbox(task_id, &request)
            .await
            .map_err(ClientError::from)
    };
    match answer {
        Ok(answer) => {
            print_resized(&answer);
            Ok(())
        }
        Err(ClientError::Api { status, body }) => {
            Err(explain_refusal(task_id, &args, status, body))
        }
        Err(other) => Err(other),
    }
}

/// Turn a refusal's `code` into what the caller does next.
fn explain_refusal(task_id: &str, args: &ResizeArgs, status: u16, body: String) -> ClientError {
    let Ok(refusal) = serde_json::from_str::<ResizeErrorBody>(&body) else {
        return ClientError::Api { status, body };
    };
    let message = match refusal.code.as_str() {
        "in_place_unavailable" => format!(
            "{}. A rebuild ends the current turn when it is your own sandbox; run `{}` to do it.",
            refusal.error,
            with_yes(task_id, args)
        ),
        "ceiling_exceeded" => format!(
            "{} {} is above the ceiling{}. Ask a person to raise the {} ceiling.",
            refusal.field.as_deref().unwrap_or("value"),
            refusal.value.as_deref().unwrap_or_default(),
            refusal
                .limit
                .as_deref()
                .map_or_else(|| " (not resizable)".to_string(), |l| format!(" {l}")),
            refusal.source.as_deref().unwrap_or("Workspace or deployment"),
        ),
        "storage_not_resizable" => {
            "The workspace is a persistent volume claim, which a resize cannot grow. Delete build output, or ask a person to raise the Workspace's `resources.storage`.".to_string()
        }
        "resize_pending" => format!(
            "{}. `moat tasks resources {task_id}` shows the stored size; the pod reaches it when \
             it grows or the next time it starts.",
            refusal.error
        ),
        "infeasible" => format!(
            "This node cannot fit that size. Run `{}` to rebuild the sandbox on a node that can; \
             it ends the current turn when it is your own sandbox, and the sandbox stays \
             pending until a node with room joins the cluster.",
            with_yes(task_id, args)
        ),
        _ => refusal.error,
    };
    ClientError::Api {
        status,
        body: message,
    }
}

fn print_resized(answer: &ResizeResponse) {
    let how = match answer.method.as_str() {
        "in_place" => "Resized in place; running processes keep going.",
        "rebuild" => "Resized by rebuilding the sandbox.",
        "next_start" => "The sandbox is stopped; its next start uses the new size.",
        _ => "The sandbox already has this size.",
    };
    println!("{how}");
    print_size("Now", &answer.current);
    println!(
        "`/sys/fs/cgroup/memory.max` is the current memory cap. `SANDBOX_MEMORY_LIMIT` and \
         `NODE_OPTIONS` in processes that were already running keep the old value."
    );
}

fn print_size(label: &str, size: &SandboxSize) {
    let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_string());
    println!(
        "{label:<10} cpu {} (request {}), memory {} (request {}), storage {}, docker {}",
        show(&size.cpu_limit),
        show(&size.cpu_request),
        show(&size.memory_limit),
        show(&size.memory_request),
        show(&size.storage),
        if size.docker_access { "on" } else { "off" },
    );
}

fn print_ceiling(ceiling: &ResizeCeiling, uses_pvc: bool) {
    let show = |bound: &Option<ResizeCeilingBound>| {
        bound.as_ref().map_or_else(
            || "not resizable".to_string(),
            |b| format!("{} ({})", b.value, b.source),
        )
    };
    let storage = if uses_pvc {
        "not resizable (persistent volume claim)".to_string()
    } else {
        show(&ceiling.storage)
    };
    println!(
        "{:<10} cpu {}, memory {}, storage {}, docker {}",
        "Ceiling",
        show(&ceiling.cpu),
        show(&ceiling.memory),
        storage,
        show(&ceiling.docker),
    );
}

pub(super) async fn resources(
    client: &MoatClient,
    config: &Config,
    task_id: &str,
) -> Result<(), ClientError> {
    let answer = client.api().sandbox_resources(task_id).await?;
    print_size("Current", &answer.current);
    print_size("Default", &answer.workspace_default);
    print_ceiling(&answer.ceiling, answer.uses_pvc);
    if config.task_id() == Some(task_id) {
        print_live_use();
    }
    Ok(())
}

/// What this container uses now, read where the agent runs.
fn print_live_use() {
    let read = |path: &str| {
        std::fs::read_to_string(path)
            .ok()
            .map(|v| v.trim().to_string())
    };
    if let Some(max) = read("/sys/fs/cgroup/memory.max") {
        let peak = read("/sys/fs/cgroup/memory.peak").unwrap_or_else(|| "-".to_string());
        println!("{:<10} memory peak {peak} of max {max} bytes", "Live");
    }
    let mounts = volume_mounts();
    if !mounts.is_empty() {
        let used = disk_use(&mounts);
        println!(
            "{:<10} workspace volume {} MiB used across {}",
            "",
            used / (1024 * 1024),
            mounts
                .iter()
                .map(|m| m.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// The mount points the workspace volume backs, as the sandbox's
/// resource-limits note lists them.
fn volume_mounts() -> Vec<PathBuf> {
    let home = dirs_home();
    [
        PathBuf::from("/opt/moatless"),
        PathBuf::from("/tmp"),
        PathBuf::from("/opt/cargo/registry"),
        PathBuf::from("/opt/cargo/git"),
        home.join(".m2"),
    ]
    .into_iter()
    .filter(|path| {
        let (Ok(own), Some(Ok(parent))) = (
            std::fs::metadata(path),
            path.parent().map(std::fs::metadata),
        ) else {
            return false;
        };
        own.dev() != parent.dev()
    })
    .collect()
}

fn dirs_home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/home/moatless"))
}

/// Bytes allocated under each of `roots` on its own filesystem, as `du -sx`
/// counts.
///
/// Each inode counts once, as in `du`: `/tmp` and the toolchain caches are
/// subPath mounts of the volume at `/opt/moatless`, so its walk reaches them too.
fn disk_use(roots: &[PathBuf]) -> u64 {
    let mut total = 0;
    let mut seen = HashSet::new();
    for root in roots {
        let Ok(meta) = std::fs::symlink_metadata(root) else {
            continue;
        };
        let device = meta.dev();
        if !seen.insert((device, meta.ino())) {
            continue;
        }
        total += meta.blocks() * 512;
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if meta.dev() != device {
                    continue;
                }
                if (meta.is_dir() || meta.nlink() > 1) && !seen.insert((device, meta.ino())) {
                    continue;
                }
                total += meta.blocks() * 512;
                if meta.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(cpu: &str, memory: &str) -> SandboxSize {
        SandboxSize {
            cpu_limit: Some(cpu.to_string()),
            memory_limit: Some(memory.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn storage_docker_and_a_decrease_need_yes() {
        let current = size("4", "8Gi");
        let args = |f: fn(&mut ResizeArgs)| {
            let mut args = ResizeArgs::default();
            f(&mut args);
            args
        };
        assert!(rebuild_reason(&args(|a| a.storage = Some("20Gi".into())), &current).is_some());
        assert!(rebuild_reason(&args(|a| a.docker = true), &current).is_some());
        assert!(rebuild_reason(&args(|a| a.memory = Some("4Gi".into())), &current).is_some());
        assert!(rebuild_reason(&args(|a| a.cpu = Some("2000m".into())), &current).is_some());
        assert_eq!(
            rebuild_reason(&args(|a| a.memory = Some("16Gi".into())), &current),
            None
        );
        assert_eq!(
            rebuild_reason(&args(|a| a.cpu = Some("4".into())), &current),
            None
        );
    }

    #[test]
    fn a_directory_or_file_reached_twice_counts_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let nested = root.join("tmp");
        std::fs::create_dir(&nested).expect("mkdir");
        std::fs::write(nested.join("big"), vec![1u8; 64 * 1024]).expect("write");
        // XFS charges a directory no blocks until its entries outgrow the inode.
        for i in 0..200 {
            std::fs::write(nested.join(format!("empty-{i}")), "").expect("write");
        }
        std::fs::hard_link(nested.join("big"), root.join("link")).expect("hard link");
        let once = disk_use(std::slice::from_ref(&root));
        assert!((64 * 1024..128 * 1024).contains(&once), "{once}");
        assert_eq!(disk_use(&[root.clone(), nested.clone()]), once);
        assert_eq!(disk_use(&[nested, root]), once);
    }

    #[test]
    fn the_yes_command_repeats_every_flag() {
        let args = ResizeArgs {
            memory: Some("16Gi".into()),
            storage: Some("50Gi".into()),
            docker: true,
            ..Default::default()
        };
        assert_eq!(
            with_yes("t1", &args),
            "moat tasks resize t1 --memory 16Gi --storage 50Gi --docker --yes"
        );
    }

    #[test]
    fn a_refusal_code_becomes_the_next_step() {
        let args = ResizeArgs {
            memory: Some("16Gi".into()),
            ..Default::default()
        };
        let body = r#"{"error":"needs a rebuild","code":"in_place_unavailable"}"#;
        let ClientError::Api { body, .. } = explain_refusal("t1", &args, 409, body.into()) else {
            panic!("an API error");
        };
        assert!(
            body.contains("moat tasks resize t1 --memory 16Gi --yes"),
            "{body}"
        );

        let body = r#"{"error":"this node cannot fit the new size","code":"infeasible"}"#;
        let ClientError::Api { body, .. } = explain_refusal("t1", &args, 409, body.into()) else {
            panic!("an API error");
        };
        assert!(
            body.contains("moat tasks resize t1 --memory 16Gi --yes` to rebuild the sandbox"),
            "{body}"
        );

        let body = r#"{"error":"x","code":"ceiling_exceeded","field":"memory","value":"64Gi","limit":"32Gi","source":"workspace"}"#;
        let ClientError::Api { body, .. } = explain_refusal("t1", &args, 403, body.into()) else {
            panic!("an API error");
        };
        assert_eq!(
            body,
            "memory 64Gi is above the ceiling 32Gi. Ask a person to raise the workspace ceiling."
        );

        let ClientError::Api { body, .. } = explain_refusal("t1", &args, 500, "oops".into()) else {
            panic!("an API error");
        };
        assert_eq!(body, "oops");
    }
}
