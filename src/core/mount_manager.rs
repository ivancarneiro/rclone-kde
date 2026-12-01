use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::Sender;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{error, info, warn};

use super::config::{augmented_path_env, resolve_binary, resolve_fusermount_binary};

const STDERR_RING_CAPACITY: usize = 50;
const FUSE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MountOptions {
    pub read_only: bool,
    pub network_mode: bool,
    pub intercept_gdocs: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountResult {
    pub success: bool,
    pub already_mounted: bool,
    pub mount_point: PathBuf,
    pub remote_name: String,
    pub error: Option<String>,
}

#[derive(Debug)]
struct ManagedMount {
    child: Child,
    rc_url: Option<String>,
    stderr_task: Option<JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MountProbe {
    NotInProcMounts,
    Healthy,
    Unhealthy,
    TimedOut,
}

/// Manages FUSE mounts (`rclone mount`), zombie detection, and `fusermount -uz` cleanup.
#[derive(Debug)]
pub struct MountManager {
    mount_root: PathBuf,
    vfs_cache_dir: PathBuf,
    rclone_conf: PathBuf,
    mounts: HashMap<String, ManagedMount>,
    mounting: HashSet<String>,
    shutting_down: Arc<AtomicBool>,
    gdoc_tx: Option<Sender<(String, String)>>,
}

impl MountManager {
    pub fn new(mount_root: PathBuf, vfs_cache_dir: PathBuf, rclone_conf: PathBuf) -> Self {
        Self {
            mount_root,
            vfs_cache_dir,
            rclone_conf,
            mounts: HashMap::new(),
            mounting: HashSet::new(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            gdoc_tx: None,
        }
    }

    pub fn set_gdoc_sender(&mut self, tx: Sender<(String, String)>) {
        self.gdoc_tx = Some(tx);
    }

    pub fn active_rc_urls(&self) -> Vec<String> {
        self.mounts
            .values()
            .filter_map(|m| m.rc_url.clone())
            .collect()
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub fn set_mount_root(&mut self, mount_root: PathBuf) {
        self.mount_root = mount_root;
    }

    pub fn mount_root(&self) -> &Path {
        &self.mount_root
    }

    pub fn get_mount_point(&self, remote_name: &str) -> PathBuf {
        self.mount_root.join(remote_name)
    }

    /// Checks whether `mount_point` appears in `/proc/mounts` content (unescaping `\040` spaces).
    pub fn is_mounted_in_proc_mounts(mount_point: &Path, proc_mounts_content: &str) -> bool {
        let target = mount_point.to_string_lossy();
        for line in proc_mounts_content.lines() {
            let mut parts = line.split_whitespace();
            let _source = parts.next();
            if let Some(raw_target) = parts.next() {
                let unescaped = raw_target.replace("\\040", " ");
                if unescaped == target.as_ref() {
                    return true;
                }
            }
        }
        false
    }

    /// Extracts all active mount targets from `/proc/mounts` located strictly under `mount_root`.
    pub fn extract_mount_points_under_root(
        mount_root: &Path,
        proc_mounts_content: &str,
    ) -> Vec<PathBuf> {
        let mut targets = Vec::new();
        for line in proc_mounts_content.lines() {
            let mut parts = line.split_whitespace();
            let _source = parts.next();
            if let Some(raw_target) = parts.next() {
                let path = PathBuf::from(raw_target.replace("\\040", " "));
                if path != mount_root && path.starts_with(mount_root) {
                    targets.push(path);
                }
            }
        }
        targets
    }

    /// Checks if `mount_point` is actively mounted and readable (not a broken `ENOTCONN` zombie).
    pub fn is_mounted_system(mount_point: &Path) -> bool {
        let Ok(content) = fs::read_to_string("/proc/mounts") else {
            return false;
        };
        if !Self::is_mounted_in_proc_mounts(mount_point, &content) {
            return false;
        }
        fs::metadata(mount_point).is_ok()
    }

    async fn probe_mount_health(mount_point: &Path, probe_timeout: Duration) -> MountProbe {
        let Ok(content) = tokio::fs::read_to_string("/proc/mounts").await else {
            return MountProbe::NotInProcMounts;
        };
        if !Self::is_mounted_in_proc_mounts(mount_point, &content) {
            return MountProbe::NotInProcMounts;
        }
        let mp = mount_point.to_path_buf();
        match timeout(
            probe_timeout,
            tokio::task::spawn_blocking(move || fs::metadata(&mp).is_ok()),
        )
        .await
        {
            Ok(Ok(true)) => MountProbe::Healthy,
            Ok(Ok(false)) | Ok(Err(_)) => MountProbe::Unhealthy,
            Err(_) => {
                warn!(
                    "FUSE metadata probe timed out for {}",
                    mount_point.display()
                );
                MountProbe::TimedOut
            }
        }
    }

    /// Non-blocking check for whether `mount_point` is mounted and responsive.
    pub async fn is_mounted_system_async(mount_point: &Path) -> bool {
        matches!(
            Self::probe_mount_health(mount_point, FUSE_PROBE_TIMEOUT).await,
            MountProbe::Healthy
        )
    }

    /// Builds the `rclone mount` CLI arguments.
    pub fn build_mount_args(
        &self,
        remote_name: &str,
        mount_point: &Path,
        opts: MountOptions,
    ) -> Vec<String> {
        let vfs_mode = if opts.network_mode { "minimal" } else { "full" };
        let mut args = vec![
            "mount".to_string(),
            format!("{remote_name}:"),
            mount_point.to_string_lossy().into_owned(),
            "--vfs-cache-mode".to_string(),
            vfs_mode.to_string(),
            "--vfs-cache-max-age".to_string(),
            "4h".to_string(),
            "--vfs-cache-max-size".to_string(),
            "5G".to_string(),
            "--cache-dir".to_string(),
            self.vfs_cache_dir.to_string_lossy().into_owned(),
            "--volname".to_string(),
            remote_name.to_string(),
            "--no-modtime".to_string(),
            "--max-size".to_string(),
            "1G".to_string(),
            "--drive-acknowledge-abuse".to_string(),
            "--allow-non-empty".to_string(),
            "--config".to_string(),
            self.rclone_conf.to_string_lossy().into_owned(),
        ];

        if opts.read_only {
            args.push("--read-only".to_string());
        }

        if opts.intercept_gdocs && self.gdoc_tx.is_some() {
            args.push("--log-level=DEBUG".to_string());
        }

        args
    }

    /// Forces a lazy unmount (`fusermount -uz`) and removes the directory only if empty.
    pub fn cleanup_zombie(&self, mount_point: &Path) {
        info!(
            "Cleaning up potential zombie mount at {}",
            mount_point.display()
        );

        let _ = run_fusermount_uz_sync(mount_point);

        if fs::read_to_string("/proc/mounts")
            .is_ok_and(|content| Self::is_mounted_in_proc_mounts(mount_point, &content))
        {
            warn!(
                "Mount point {} still present in /proc/mounts after fusermount -uz; skipping directory pruning",
                mount_point.display()
            );
            return;
        }

        Self::prune_empty_mount_dir(mount_point);
    }

    async fn cleanup_zombie_async(mount_point: &Path) {
        info!(
            "Cleaning up potential zombie mount at {}",
            mount_point.display()
        );

        let _ = run_fusermount_uz_async(mount_point).await;

        if tokio::fs::read_to_string("/proc/mounts")
            .await
            .is_ok_and(|content| Self::is_mounted_in_proc_mounts(mount_point, &content))
        {
            warn!(
                "Mount point {} still present in /proc/mounts after fusermount -uz; skipping directory pruning",
                mount_point.display()
            );
            return;
        }

        let mp = mount_point.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || Self::prune_empty_mount_dir(&mp)).await;
    }

    fn prune_empty_mount_dir(mount_point: &Path) {
        if fs::symlink_metadata(mount_point).is_err() {
            return;
        }
        if Self::remove_empty_dirs_bottom_up(mount_point) {
            info!(
                "Removed stale empty mount directory {}",
                mount_point.display()
            );
        } else {
            warn!(
                "Could not remove stale mount directory {} (contains files)",
                mount_point.display()
            );
        }
    }

    /// Recursively removes empty directories bottom-up without following symlinks or deleting files.
    fn remove_empty_dirs_bottom_up(dir: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return false;
        }

        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };

        let mut all_empty = true;
        for entry in entries.flatten() {
            let path = entry.path();
            match fs::symlink_metadata(&path) {
                Ok(child_meta) if !child_meta.file_type().is_symlink() && child_meta.is_dir() => {
                    if !Self::remove_empty_dirs_bottom_up(&path) {
                        all_empty = false;
                    }
                }
                _ => {
                    all_empty = false;
                }
            }
        }

        all_empty && fs::remove_dir(dir).is_ok()
    }

    /// Terminates all managed mount processes and sweeps the mount root with `fusermount -uz`.
    pub fn cleanup_all(&mut self) {
        info!("Performing global mount cleanup...");

        let mount_root = self.mount_root.clone();
        for (remote, mut managed) in self.mounts.drain() {
            info!("Terminating managed rclone mount for {remote}...");
            if let Some(handle) = managed.stderr_task.take() {
                handle.abort();
            }
            let _ = run_fusermount_uz_sync(&mount_root.join(&remote));
            let _ = managed.child.start_kill();
            let _ = managed.child.try_wait();
        }

        if let Ok(proc_mounts) = fs::read_to_string("/proc/mounts") {
            for target in Self::extract_mount_points_under_root(&self.mount_root, &proc_mounts) {
                self.cleanup_zombie(&target);
            }
        }

        if !self.mount_root.exists() {
            return;
        }

        let proc_mounts = fs::read_to_string("/proc/mounts").ok();
        match fs::read_dir(&self.mount_root) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let in_proc_mounts = proc_mounts
                        .as_deref()
                        .is_some_and(|c| Self::is_mounted_in_proc_mounts(&path, c));
                    if in_proc_mounts {
                        self.cleanup_zombie(&path);
                        continue;
                    }
                    match entry.file_type() {
                        Ok(ft) if ft.is_dir() => self.cleanup_zombie(&path),
                        Err(_) => self.cleanup_zombie(&path),
                        Ok(_) => {}
                    }
                }
            }
            Err(err) => {
                error!(
                    "Global mount cleanup failed reading {}: {err}",
                    self.mount_root.display()
                );
            }
        }
    }

    /// Launches a supervised `rclone mount` process and waits up to 30s for confirmation without holding the manager lock.
    pub async fn mount_remote(
        manager: &Arc<AsyncMutex<Self>>,
        remote_name: &str,
        opts: MountOptions,
    ) -> Result<MountResult> {
        let (mount_point, vfs_cache_dir, base_args, gdoc_tx, shutting_down) = {
            let mut mgr = manager.lock().await;
            let mount_point = mgr.get_mount_point(remote_name);
            if mgr.shutting_down.load(Ordering::SeqCst) {
                return Ok(MountResult {
                    success: false,
                    already_mounted: false,
                    mount_point,
                    remote_name: remote_name.to_string(),
                    error: Some("Application is shutting down".to_string()),
                });
            }
            if !mgr.mounting.insert(remote_name.to_string()) {
                return Ok(MountResult {
                    success: false,
                    already_mounted: false,
                    mount_point,
                    remote_name: remote_name.to_string(),
                    error: Some(format!("Mount already in progress for {remote_name}")),
                });
            }
            let args = mgr.build_mount_args(remote_name, &mount_point, opts);
            let gdoc_tx = if opts.intercept_gdocs {
                mgr.gdoc_tx.clone()
            } else {
                None
            };
            (
                mount_point,
                mgr.vfs_cache_dir.clone(),
                args,
                gdoc_tx,
                Arc::clone(&mgr.shutting_down),
            )
        };

        let outcome = Self::mount_remote_unlocked(
            manager,
            remote_name,
            mount_point,
            vfs_cache_dir,
            base_args,
            gdoc_tx,
            shutting_down,
        )
        .await;

        manager.lock().await.mounting.remove(remote_name);
        outcome
    }

    async fn mount_remote_unlocked(
        manager: &Arc<AsyncMutex<Self>>,
        remote_name: &str,
        mount_point: PathBuf,
        vfs_cache_dir: PathBuf,
        base_args: Vec<String>,
        gdoc_tx: Option<Sender<(String, String)>>,
        shutting_down: Arc<AtomicBool>,
    ) -> Result<MountResult> {
        if Self::is_mounted_system_async(&mount_point).await {
            info!("Skipping mount for {remote_name}: already mounted.");
            return Ok(MountResult {
                success: true,
                already_mounted: true,
                mount_point,
                remote_name: remote_name.to_string(),
                error: None,
            });
        }

        Self::cleanup_zombie_async(&mount_point).await;
        tokio::fs::create_dir_all(&mount_point)
            .await
            .with_context(|| format!("Failed to create mount point {}", mount_point.display()))?;
        tokio::fs::create_dir_all(&vfs_cache_dir)
            .await
            .with_context(|| {
                format!("Failed to create VFS cache dir {}", vfs_cache_dir.display())
            })?;

        let rclone_bin = resolve_binary("rclone");
        let mut args = base_args;
        let rc_addr = allocate_loopback_rc_addr();
        if let Some(ref addr) = rc_addr {
            args.extend([
                "--rc".to_string(),
                "--rc-addr".to_string(),
                addr.clone(),
                "--rc-no-auth".to_string(),
            ]);
        }
        info!("Executing managed mount for {remote_name}");

        let mut child = Command::new(rclone_bin)
            .args(&args)
            .env("PATH", augmented_path_env())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Failed to spawn rclone mount for {remote_name}"))?;

        let capture_errors = Arc::new(AtomicBool::new(true));
        let recent_errors = Arc::new(StdMutex::new(VecDeque::with_capacity(STDERR_RING_CAPACITY)));
        let mut stderr_task = child.stderr.take().map(|pipe| {
            spawn_stderr_drain(
                pipe,
                remote_name.to_string(),
                gdoc_tx,
                Arc::clone(&capture_errors),
                Arc::clone(&recent_errors),
            )
        });

        let mut probe_timeouts = 0u8;
        for step in 1..=30 {
            sleep(Duration::from_secs(1)).await;

            if shutting_down.load(Ordering::SeqCst) {
                Self::abort_unregistered_mount(&mut child, &mut stderr_task, &mount_point).await;
                return Ok(MountResult {
                    success: false,
                    already_mounted: false,
                    mount_point,
                    remote_name: remote_name.to_string(),
                    error: Some("Mount aborted due to shutdown".to_string()),
                });
            }

            match Self::probe_mount_health(&mount_point, FUSE_PROBE_TIMEOUT).await {
                MountProbe::Healthy => {
                    info!("Mount confirmed for {remote_name} after {step}s");
                    capture_errors.store(false, Ordering::Relaxed);
                    if let Ok(mut ring) = recent_errors.lock() {
                        ring.clear();
                    }
                    let rc_url = rc_addr.map(|addr| format!("http://{addr}"));
                    let mut mgr = manager.lock().await;
                    mgr.mounting.remove(remote_name);
                    if mgr.shutting_down.load(Ordering::SeqCst) {
                        drop(mgr);
                        Self::abort_unregistered_mount(&mut child, &mut stderr_task, &mount_point)
                            .await;
                        return Ok(MountResult {
                            success: false,
                            already_mounted: false,
                            mount_point,
                            remote_name: remote_name.to_string(),
                            error: Some("Mount aborted due to shutdown".to_string()),
                        });
                    }
                    mgr.mounts.insert(
                        remote_name.to_string(),
                        ManagedMount {
                            child,
                            rc_url,
                            stderr_task: stderr_task.take(),
                        },
                    );
                    return Ok(MountResult {
                        success: true,
                        already_mounted: false,
                        mount_point,
                        remote_name: remote_name.to_string(),
                        error: None,
                    });
                }
                MountProbe::TimedOut => {
                    probe_timeouts += 1;
                    if probe_timeouts >= 2 {
                        warn!("Aborting mount for {remote_name}: FUSE probe timed out repeatedly");
                        break;
                    }
                }
                MountProbe::NotInProcMounts | MountProbe::Unhealthy => {}
            }

            if let Some(status) = child.try_wait()? {
                if let Some(mut handle) = stderr_task.take()
                    && timeout(Duration::from_millis(500), &mut handle)
                        .await
                        .is_err()
                {
                    handle.abort();
                }
                let tail = collect_recent_errors(&recent_errors);
                let err_msg = if tail.is_empty() {
                    format!("Process exited early with status {status}")
                } else {
                    tail
                };
                error!("Rclone mount failed for {remote_name}: {err_msg}");
                return Ok(MountResult {
                    success: false,
                    already_mounted: false,
                    mount_point,
                    remote_name: remote_name.to_string(),
                    error: Some(err_msg),
                });
            }
        }

        Self::abort_unregistered_mount(&mut child, &mut stderr_task, &mount_point).await;
        let tail = collect_recent_errors(&recent_errors);
        let base_msg = if probe_timeouts >= 2 {
            "Mount point stopped responding during verification (FUSE timeout)"
        } else {
            "Mount launched but did not appear within 30s timeout"
        };
        let err_msg = if tail.is_empty() {
            base_msg.to_string()
        } else {
            format!("{base_msg}: {tail}")
        };
        error!("Rclone mount failed for {remote_name}: {err_msg}");
        Ok(MountResult {
            success: false,
            already_mounted: false,
            mount_point,
            remote_name: remote_name.to_string(),
            error: Some(err_msg),
        })
    }

    async fn abort_unregistered_mount(
        child: &mut Child,
        stderr_task: &mut Option<JoinHandle<()>>,
        mount_point: &Path,
    ) {
        if let Some(handle) = stderr_task.take() {
            handle.abort();
        }
        let _ = child.start_kill();
        let _ = timeout(Duration::from_secs(3), child.wait()).await;
        let _ = run_fusermount_uz_async(mount_point).await;
    }

    /// Cleanly unmounts via `fusermount -uz`, then stops the managed process without holding the manager lock.
    pub async fn unmount_remote(manager: &Arc<AsyncMutex<Self>>, remote_name: &str) -> bool {
        let (mount_point, managed) = {
            let mut mgr = manager.lock().await;
            (
                mgr.get_mount_point(remote_name),
                mgr.mounts.remove(remote_name),
            )
        };
        info!("Unmounting {remote_name}...");

        let unmount_ok = run_fusermount_uz_async(&mount_point).await;

        if let Some(mut managed) = managed {
            if timeout(Duration::from_secs(2), managed.child.wait())
                .await
                .is_err()
            {
                let _ = managed.child.start_kill();
                let _ = timeout(Duration::from_secs(3), managed.child.wait()).await;
            }
            if let Some(handle) = managed.stderr_task.take() {
                handle.abort();
            }
        }

        unmount_ok
    }
}

fn run_fusermount_uz_sync(mount_point: &Path) -> bool {
    let fusermount = resolve_fusermount_binary();
    match StdCommand::new(fusermount)
        .args(["-uz"])
        .arg(mount_point)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => status.success(),
        Err(err) => {
            error!("fusermount failed for {}: {err}", mount_point.display());
            false
        }
    }
}

async fn run_fusermount_uz_async(mount_point: &Path) -> bool {
    let fusermount = resolve_fusermount_binary();
    match Command::new(fusermount)
        .args(["-uz"])
        .arg(mount_point)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(status) => status.success(),
        Err(err) => {
            error!("fusermount failed for {}: {err}", mount_point.display());
            false
        }
    }
}

fn collect_recent_errors(recent_errors: &Arc<StdMutex<VecDeque<String>>>) -> String {
    let Ok(ring) = recent_errors.lock() else {
        return String::new();
    };
    ring.iter().cloned().collect::<Vec<_>>().join("\n")
}

fn spawn_stderr_drain<R>(
    pipe: R,
    remote: String,
    gdoc_tx: Option<Sender<(String, String)>>,
    capture_errors: Arc<AtomicBool>,
    recent_errors: Arc<StdMutex<VecDeque<String>>>,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(pipe);
        let mut buf = Vec::with_capacity(512);
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => break,
                Ok(_) => {
                    while matches!(buf.last(), Some(b'\n' | b'\r')) {
                        buf.pop();
                    }
                    let line = String::from_utf8_lossy(&buf);
                    if capture_errors.load(Ordering::Relaxed)
                        && let Ok(mut ring) = recent_errors.lock()
                    {
                        if ring.len() >= STDERR_RING_CAPACITY {
                            ring.pop_front();
                        }
                        ring.push_back(line.as_ref().to_string());
                    }
                    if let Some(ref tx) = gdoc_tx
                        && let Some(rel_path) = parse_zero_read_gdoc_path(line.as_ref())
                    {
                        let _ = tx.try_send((remote.clone(), rel_path));
                    }
                }
                Err(err) => {
                    warn!("Error reading rclone mount stderr for {remote}: {err}");
                    break;
                }
            }
        }
    })
}

fn allocate_loopback_rc_addr() -> Option<String> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let addr = listener.local_addr().ok()?;
    Some(addr.to_string())
}

/// Extracts relative mount path from `rclone mount` debug logs when an empty read (`n=0, err=EOF`) occurs on an exportable Google Doc.
pub fn parse_zero_read_gdoc_path(line: &str) -> Option<String> {
    const PREFIX: &str = "DEBUG : ";
    const SUFFIX: &str = "): >_readAt: n=0, err=EOF";
    const GDOC_EXTS: [&str; 7] = [".docx", ".xlsx", ".pptx", ".odt", ".ods", ".odp", ".svg"];

    let after_prefix = line.split_once(PREFIX)?.1;
    let without_suffix = after_prefix.strip_suffix(SUFFIX)?;
    let ptr_idx = without_suffix.rfind("(0x")?;
    let rel_path = without_suffix[..ptr_idx].trim();
    if rel_path.is_empty() || rel_path.starts_with(".Trash-") {
        return None;
    }

    let basename = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if basename.starts_with(".~lock.") {
        return None;
    }

    let lower = basename.to_ascii_lowercase();
    if GDOC_EXTS.iter().any(|ext| lower.ends_with(ext)) {
        Some(rel_path.to_string())
    } else {
        None
    }
}

impl Drop for MountManager {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.cleanup_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn builds_mount_args_for_default_read_only_and_network_modes() {
        let mgr = MountManager::new(
            PathBuf::from("/tmp/RcloneMounts"),
            PathBuf::from("/tmp/vfs"),
            PathBuf::from("/tmp/rclone.conf"),
        );
        let mp = mgr.get_mount_point("gdrive");

        let default_args = mgr.build_mount_args("gdrive", &mp, MountOptions::default());
        assert!(
            default_args
                .windows(2)
                .any(|w| w == ["--vfs-cache-mode", "full"])
        );
        assert!(default_args.windows(2).any(|w| w == ["--max-size", "1G"]));
        assert!(default_args.contains(&"--allow-non-empty".to_string()));
        assert!(!default_args.contains(&"--read-only".to_string()));

        let safe_args = mgr.build_mount_args(
            "gdrive",
            &mp,
            MountOptions {
                read_only: true,
                network_mode: true,
                intercept_gdocs: false,
            },
        );
        assert!(
            safe_args
                .windows(2)
                .any(|w| w == ["--vfs-cache-mode", "minimal"])
        );
        assert!(safe_args.contains(&"--read-only".to_string()));
        assert!(!safe_args.contains(&"--log-level=DEBUG".to_string()));
    }

    #[test]
    fn enables_debug_log_only_for_drive_mounts_with_gdoc_sender() {
        let mut mgr = MountManager::new(
            PathBuf::from("/tmp/RcloneMounts"),
            PathBuf::from("/tmp/vfs"),
            PathBuf::from("/tmp/rclone.conf"),
        );
        let mp = mgr.get_mount_point("gdrive");

        let without_sender = mgr.build_mount_args(
            "gdrive",
            &mp,
            MountOptions {
                intercept_gdocs: true,
                ..MountOptions::default()
            },
        );
        assert!(!without_sender.contains(&"--log-level=DEBUG".to_string()));

        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        mgr.set_gdoc_sender(tx);

        let non_drive = mgr.build_mount_args(
            "s3remote",
            &mp,
            MountOptions {
                intercept_gdocs: false,
                ..MountOptions::default()
            },
        );
        assert!(!non_drive.contains(&"--log-level=DEBUG".to_string()));

        let drive_with_sender = mgr.build_mount_args(
            "gdrive",
            &mp,
            MountOptions {
                intercept_gdocs: true,
                ..MountOptions::default()
            },
        );
        assert!(drive_with_sender.contains(&"--log-level=DEBUG".to_string()));
    }

    #[test]
    fn extracts_mount_points_under_root_from_proc_mounts() {
        let root = Path::new("/home/user/RcloneMounts");
        let proc_mounts = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0\n\
rclone: /home/user/RcloneMounts fuse.rclone rw 0 0\n\
gdrive: /home/user/RcloneMounts/ivan fuse.rclone rw,nosuid,nodev 0 0\n\
work: /home/user/RcloneMounts/My\\040Drive fuse.rclone rw 0 0\n\
other: /home/user/OtherMounts/gdrive fuse.rclone rw 0 0\n";

        let extracted = MountManager::extract_mount_points_under_root(root, proc_mounts);
        assert_eq!(
            extracted,
            vec![
                PathBuf::from("/home/user/RcloneMounts/ivan"),
                PathBuf::from("/home/user/RcloneMounts/My Drive"),
            ]
        );
    }

    #[test]
    fn detects_mount_points_in_proc_mounts_including_spaces() {
        let proc_mounts = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0\n\
gdrive: /home/user/RcloneMounts/My\\040Drive fuse.rclone rw,nosuid,nodev 0 0\n";

        assert!(MountManager::is_mounted_in_proc_mounts(
            Path::new("/home/user/RcloneMounts/My Drive"),
            proc_mounts
        ));
        assert!(!MountManager::is_mounted_in_proc_mounts(
            Path::new("/home/user/RcloneMounts/Other"),
            proc_mounts
        ));
    }

    #[test]
    fn cleanup_zombie_removes_only_empty_stale_directory() {
        let root = tempdir().expect("tempdir");
        let mgr = MountManager::new(
            root.path().to_path_buf(),
            root.path().join("vfs"),
            root.path().join("rclone.conf"),
        );

        let empty_dir = mgr.get_mount_point("stale_empty");
        fs::create_dir_all(empty_dir.join("a/b/c")).expect("create nested empty dirs");
        mgr.cleanup_zombie(&empty_dir);
        assert!(
            !empty_dir.exists(),
            "stale mount dir with only empty subdirectories should be pruned"
        );

        let non_empty_dir = mgr.get_mount_point("non_empty");
        fs::create_dir_all(&non_empty_dir).expect("create non-empty dir");
        fs::write(non_empty_dir.join("keep.txt"), "data").expect("write file");
        mgr.cleanup_zombie(&non_empty_dir);
        assert!(non_empty_dir.exists(), "non-empty dir must never be wiped");
    }

    #[test]
    fn parses_zero_read_gdoc_log_lines() {
        let gdoc_line = "2026/11/13 12:06:56 DEBUG : docs/0. TICKET 1223 (v1).docx(0xc000930380): >_readAt: n=0, err=EOF";
        assert_eq!(
            parse_zero_read_gdoc_path(gdoc_line).as_deref(),
            Some("docs/0. TICKET 1223 (v1).docx")
        );

        let lock_line = "2026/11/13 12:06:56 DEBUG : docs/.~lock.file.docx#(0xc000930380): >_readAt: n=0, err=EOF";
        assert_eq!(parse_zero_read_gdoc_path(lock_line), None);

        let trash_line = "2026/11/13 12:06:56 DEBUG : .Trash-1000/files/old.docx(0xc000930380): >_readAt: n=0, err=EOF";
        assert_eq!(parse_zero_read_gdoc_path(trash_line), None);

        let non_gdoc_line = "2026/11/13 12:06:56 DEBUG : archive/backup.tar.gz(0xc000930380): >_readAt: n=0, err=EOF";
        assert_eq!(parse_zero_read_gdoc_path(non_gdoc_line), None);
    }

    #[tokio::test]
    async fn stderr_drain_handles_large_output_invalid_utf8_and_bounds_ring_buffer() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let capture_errors = Arc::new(AtomicBool::new(true));
        let recent_errors = Arc::new(StdMutex::new(VecDeque::with_capacity(STDERR_RING_CAPACITY)));

        // Write >256 KiB (>4x 64 KiB pipe buffer), >100 lines, invalid UTF-8 bytes, then a valid gdoc DEBUG line.
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 130 ]; do printf 'line-%03d %02048d\\n' $i 0 >&2; i=$((i+1)); done; \
                 printf 'bad-utf8-\\377\\376-line\\n' >&2; \
                 printf '2026/12/01 10:00:00 DEBUG : docs/sheet.xlsx(0xc0001): >_readAt: n=0, err=EOF\\n' >&2",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh writer");

        let pipe = child.stderr.take().expect("stderr pipe");
        let drain_handle = spawn_stderr_drain(
            pipe,
            "gdrive".to_string(),
            Some(tx),
            Arc::clone(&capture_errors),
            Arc::clone(&recent_errors),
        );

        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("writer must not deadlock on full stderr pipe")
            .expect("wait status");
        assert!(status.success());

        timeout(Duration::from_secs(2), drain_handle)
            .await
            .expect("drain task finishes")
            .expect("drain join");

        let gdoc_event = rx.try_recv().expect("gdoc event after invalid utf8");
        assert_eq!(
            gdoc_event,
            ("gdrive".to_string(), "docs/sheet.xlsx".to_string())
        );

        {
            let ring = recent_errors.lock().expect("lock ring");
            assert_eq!(ring.len(), STDERR_RING_CAPACITY);
            assert!(
                ring.back()
                    .is_some_and(|last| last.contains("docs/sheet.xlsx"))
            );
        }

        // Verify capture_errors = false skips recording lines.
        let capture_disabled = Arc::new(AtomicBool::new(false));
        let empty_errors = Arc::new(StdMutex::new(VecDeque::with_capacity(STDERR_RING_CAPACITY)));
        let mut child2 = Command::new("/bin/sh")
            .args(["-c", "echo 'ignored error line' >&2"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh writer 2");
        let drain2 = spawn_stderr_drain(
            child2.stderr.take().expect("stderr pipe 2"),
            "gdrive".to_string(),
            None,
            capture_disabled,
            Arc::clone(&empty_errors),
        );
        assert!(child2.wait().await.expect("wait 2").success());
        drain2.await.expect("drain 2");
        assert!(empty_errors.lock().expect("lock empty").is_empty());
    }

    #[tokio::test]
    async fn stderr_drain_does_not_block_when_gdoc_channel_is_full() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let capture_errors = Arc::new(AtomicBool::new(false));
        let recent_errors = Arc::new(StdMutex::new(VecDeque::new()));

        // Emit >128 KiB of matching Google Doc debug lines with a full capacity-1 channel and no consumer.
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 1400 ]; do \
                 printf '2026/12/01 10:00:00 DEBUG : folder/doc_%04d.docx(0xc0001): >_readAt: n=0, err=EOF\\n' $i >&2; \
                 i=$((i+1)); done",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh gdoc flood");

        let pipe = child.stderr.take().expect("stderr pipe");
        let drain_handle = spawn_stderr_drain(
            pipe,
            "gdrive".to_string(),
            Some(tx),
            capture_errors,
            recent_errors,
        );

        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("writer must not block when gdoc channel is full")
            .expect("wait status");
        assert!(status.success());

        timeout(Duration::from_secs(2), drain_handle)
            .await
            .expect("drain task finishes")
            .expect("drain join");
    }
}
