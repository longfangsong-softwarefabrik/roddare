//! Network setup for Container Services: a per-Machine bridge, one veth pair
//! and network namespace per Instance, plus the forwarding/NAT rules that let
//! Instances reach the outside world (ADR 0005).
//!
//! This is *mechanism*: it answers "how do I wire an Instance into the
//! Machine's network", never "which Services should run where" — those
//! decisions live in `domain/`. The single caller today is
//! [`crate::application::keeper`].
//!
//! Implementation note: we shell out to `ip` and `iptables` instead of pulling
//! in a netlink crate. This is what CNI plugins do under the hood, it keeps
//! the dependency surface small, and every operation is observable with
//! standard tools when something goes wrong on an operator's Machine.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Name of the per-Machine bridge every Instance attaches to.
pub const BRIDGE_NAME: &str = "roddare0";

/// The subnet the bridge owns, without the prefix length. Chosen far from the
/// typical 192.168/10.x home and office ranges so it does not collide with an
/// operator's LAN; a Machine whose LAN actually uses this range would need a
/// different one, which is a future configuration knob, not a current concern
/// (PRD: clusters live on one network operated by a single trusted group).
pub const BRIDGE_SUBNET: &str = "10.200.0";

/// First usable address in [`BRIDGE_SUBNET`]; the bridge itself owns it.
pub const GATEWAY_IP: &str = "10.200.0.1";

/// Where IP allocations are persisted, so a Keeper restart reuses addresses
/// instead of handing the same IP to two Instances (or leaking them).
const ALLOCATIONS_FILE: &str = "network-allocations.json";

/// The network state of one Instance: its address on the bridge and the
/// namespace its process will run in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstanceNetwork {
    /// Address assigned to this Instance, e.g. `10.200.0.3`.
    pub ip: String,
    /// Name of the network namespace holding the Instance's side of the veth.
    pub netns: String,
}

/// Bring the Machine's bridge up (idempotent) and make sure outbound traffic
/// from Instances is forwarded and NATed. Safe to call on every Keeper start.
pub fn ensure_bridge() -> Result<()> {
    if !bridge_exists(BRIDGE_NAME)? {
        run_ip(&["link", "add", BRIDGE_NAME, "type", "bridge"])?;
        run_ip(&[
            "addr",
            "add",
            &format!("{GATEWAY_IP}/24"),
            "dev",
            BRIDGE_NAME,
        ])?;
    }
    run_ip(&["link", "set", BRIDGE_NAME, "up"])?;

    // Forwarding and NAT are host-global settings; writing them repeatedly is
    // harmless and self-heals after an operator resets sysctl or flushes rules.
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1")
        .context("enabling IPv4 forwarding (is this process root?)")?;
    let nat = Command::new("iptables")
        .args([
            "-t",
            "nat",
            "-A",
            "POSTROUTING",
            "-s",
            &format!("{BRIDGE_SUBNET}.0/24"),
            "-j",
            "MASQUERADE",
        ])
        .status()
        .context("running iptables for Instance NAT")?;
    if !nat.success() {
        // A duplicate MASQUERADE rule is not fatal — the kernel allows it and
        // traffic still flows. Only a real failure (no iptables, no permission)
        // matters, and that shows up as a non-zero exit we cannot distinguish
        // here, so warn rather than fail: Instances keep working for inbound
        // name resolution even without outbound NAT.
        eprintln!("roddare: WARNING: iptables MASQUERADE rule failed; Instances may not reach outside networks");
    }
    Ok(())
}

/// Allocate a network namespace and bridge address for one Instance, wiring up
/// its veth pair. Returns the assigned [`InstanceNetwork`].
///
/// The caller owns cleanup: when the Instance is removed, call
/// [`teardown_instance`] with the same values.
pub fn setup_instance(service: &str, state_dir: &Path) -> Result<InstanceNetwork> {
    let mut allocations = load_allocations(state_dir)?;

    // Reuse an allocation for this Service if one exists (Keeper restart with
    // the Instance still assigned): the address must stay stable so callers'
    // DNS entries do not flap.
    let ip = match allocations.get(service) {
        Some(existing) => existing.clone(),
        None => next_free_ip(&allocations)?,
    };

    let netns = format!("roddare-{service}");
    let veth_host = format!("veth-{service}");

    // If this Service already has a namespace, tear it down first so the call
    // is idempotent: a Keeper restart re-runs setup for still-assigned
    // Instances, and the address must stay stable (the allocation file keeps
    // it) while the veth/namespace are rebuilt fresh.
    if netns_exists(&netns)? {
        let _ = Command::new("ip")
            .args(["netns", "del", &netns])
            .status();
    }
    if device_exists(&veth_host)? {
        let _ = Command::new("ip")
            .args(["link", "del", &veth_host])
            .status();
    }

    run_ip(&["netns", "add", &netns])?;
    // Create the pair with a temporary peer name (kernel limit: 15 chars),
    // move the peer into the namespace, then rename it to eth0 there.
    let peer_tmp = format!("vethp-{service}");
    run_ip(&[
        "link",
        "add",
        &veth_host,
        "type",
        "veth",
        "peer",
        "name",
        &peer_tmp,
    ])?;
    run_ip(&["link", "set", &veth_host, "master", BRIDGE_NAME])?;
    run_ip(&["link", "set", &veth_host, "up"])?;

    run_ip(&["link", "set", &peer_tmp, "netns", &netns])?;
    run_ip(&[
        "netns", "exec", &netns, "ip", "link", "set", &peer_tmp, "name", "eth0",
    ])?;
    run_ip(&[
        "netns", "exec", &netns, "ip", "addr", "add", &format!("{ip}/24"), "dev", "eth0",
    ])?;
    run_ip(&["netns", "exec", &netns, "ip", "link", "set", "eth0", "up"])?;
    run_ip(&[
        "netns", "exec", &netns, "ip", "route", "add", "default", "via", GATEWAY_IP,
    ])?;

    allocations.insert(service.to_string(), ip.clone());
    save_allocations(state_dir, &allocations)?;

    Ok(InstanceNetwork { ip, netns })
}

/// Remove everything [`setup_instance`] created for one Service. Best-effort:
/// a missing namespace or veth is not an error (the Instance may already be
/// gone), but the allocation must still be freed so the address can be reused.
pub fn teardown_instance(service: &str, state_dir: &Path) -> Result<()> {
    let netns = format!("roddare-{service}");
    let veth_host = format!("veth-{service}");
    if netns_exists(&netns)? {
        let _ = Command::new("ip")
            .args(["netns", "del", &netns])
            .status();
    }
    // Deleting the namespace already removed its end of the veth pair; only
    // the host-side name can linger (e.g. if a previous teardown was killed
    // mid-way), so check before attempting removal.
    if device_exists(&veth_host)? {
        let _ = Command::new("ip")
            .args(["link", "del", &veth_host])
            .status();
    }

    let mut allocations = load_allocations(state_dir)?;
    allocations.remove(service);
    save_allocations(state_dir, &allocations)
}

/// The next address in [`BRIDGE_SUBNET`] not already allocated and not the
/// gateway. Scans from `.2` upward; at cluster scale (tens of Instances per
/// Machine) a linear scan is instant.
fn next_free_ip(allocations: &BTreeMap<String, String>) -> Result<String> {
    let taken: std::collections::HashSet<&str> = allocations.values().map(String::as_str).collect();
    for host in 2..=254u8 {
        let candidate = format!("{BRIDGE_SUBNET}.{host}");
        if candidate == GATEWAY_IP || taken.contains(candidate.as_str()) {
            continue;
        }
        return Ok(candidate);
    }
    bail!("no free addresses left in {BRIDGE_SUBNET}/24")
}

fn allocations_path(state_dir: &Path) -> PathBuf {
    state_dir.join(ALLOCATIONS_FILE)
}

fn load_allocations(state_dir: &Path) -> Result<BTreeMap<String, String>> {
    let path = allocations_path(state_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_allocations(state_dir: &Path, allocations: &BTreeMap<String, String>) -> Result<()> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let json = serde_json::to_string_pretty(allocations)?;
    // Write-then-rename so a crash mid-write cannot leave a half file that the
    // next start would reject.
    let tmp = allocations_path(state_dir).with_extension("tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, allocations_path(state_dir))
        .context("renaming allocation file into place")?;
    Ok(())
}

fn bridge_exists(name: &str) -> Result<bool> {
    let out = Command::new("ip")
        .args(["link", "show", name])
        .output()
        .context("running ip link show")?;
    Ok(out.status.success())
}

/// Whether a network namespace with this name exists.
///
/// Checks for the bind-mount file under `/run/netns` rather than parsing
/// `ip netns list`: the listing appends an `(id: N)` suffix on some iproute2
/// versions, and a stale mount file is exactly the leftover that makes
/// `ip netns add` fail with "File exists".
fn netns_exists(name: &str) -> Result<bool> {
    Ok(Path::new("/run/netns").join(name).exists())
}

/// Whether a network device with this name exists on the Machine.
fn device_exists(name: &str) -> Result<bool> {
    let out = Command::new("ip")
        .args(["link", "show", name])
        .output()
        .context("running ip link show")?;
    Ok(out.status.success())
}

fn run_ip(args: &[&str]) -> Result<()> {
    let status = Command::new("ip")
        .args(args)
        .status()
        .with_context(|| format!("spawning `ip {}`", args.join(" ")))?;
    if !status.success() {
        bail!(
            "`ip {}` exited with {:?}",
            args.join(" "),
            status.code()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_free_ip_skips_gateway_and_allocated() {
        let mut allocations = BTreeMap::new();
        // .2 and the gateway-adjacent slot are taken.
        allocations.insert("web".into(), "10.200.0.2".into());
        assert_eq!(next_free_ip(&allocations).unwrap(), "10.200.0.3");

        allocations.insert("api".into(), "10.200.0.3".into());
        assert_eq!(next_free_ip(&allocations).unwrap(), "10.200.0.4");
    }

    #[test]
    fn next_free_ip_never_returns_the_gateway() {
        // Even with nothing allocated, .1 is the bridge itself.
        let allocations = BTreeMap::new();
        assert_eq!(next_free_ip(&allocations).unwrap(), "10.200.0.2");
    }

    #[test]
    fn next_free_ip_fails_when_exhausted() {
        let mut allocations = BTreeMap::new();
        for host in 2..=254u8 {
            allocations.insert(format!("svc{host}"), format!("{BRIDGE_SUBNET}.{host}"));
        }
        assert!(next_free_ip(&allocations).is_err());
    }

    #[test]
    fn allocations_round_trip_through_disk() {
        let dir = std::env::temp_dir().join(format!("roddare-net-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut allocations = BTreeMap::new();
        allocations.insert("web".to_string(), "10.200.0.2".to_string());
        save_allocations(&dir, &allocations).unwrap();

        let loaded = load_allocations(&dir).unwrap();
        assert_eq!(loaded, allocations);
        // No temp file left behind.
        assert!(!dir.join("network-allocations.tmp").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_allocations_file_is_empty_not_an_error() {
        let dir = std::env::temp_dir().join(format!("roddare-net-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_allocations(&dir).unwrap().is_empty());
    }
}