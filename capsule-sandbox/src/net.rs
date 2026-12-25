//! Faults on the segment. All of them live on the router, which no ordinary user can touch, and
//! none of them is in a binary under test (rules F1, F5).

use std::fmt::Write as _;
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{Context as _, Failure, Reason, Result};
use crate::guest::Spec;
use crate::machine::Machine;

/// How a guest's link behaves, in both directions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shape {
    /// Added delay.
    pub delay_ms: u32,
    /// Random spread around the delay.
    pub jitter_ms: u32,
    /// Packets lost, in percent.
    pub loss: u8,
    /// Packets sent twice, in percent.
    pub duplicate: u8,
    /// Packets that overtake others, in percent. Needs a delay to overtake in.
    pub reorder: u8,
    /// Bandwidth, or 0 for all of it.
    pub rate_kbit: u32,
}

impl Shape {
    fn netem(&self) -> String {
        let mut words = String::from("netem limit 10000");
        if self.delay_ms > 0 || self.reorder > 0 {
            let _ = write!(
                words,
                " delay {}ms {}ms",
                self.delay_ms.max(1),
                self.jitter_ms
            );
        }
        if self.loss > 0 {
            let _ = write!(words, " loss {}%", self.loss);
        }
        if self.duplicate > 0 {
            let _ = write!(words, " duplicate {}%", self.duplicate);
        }
        if self.reorder > 0 {
            let _ = write!(words, " reorder {}%", self.reorder);
        }
        if self.rate_kbit > 0 {
            let _ = write!(words, " rate {}kbit", self.rate_kbit);
        }
        words
    }

    /// The router's script that gives `guest` this link. What leaves the router's port is shaped
    /// there, and what enters it is sent through a device of its own first, since only what leaves
    /// a device can be shaped.
    pub fn script(&self, guest: &Spec) -> Result<String> {
        for percent in [self.loss, self.duplicate, self.reorder] {
            if percent > 100 {
                return Err(Failure::new(Reason::Usage, "a percentage is 0 to 100"));
            }
        }
        let (port, netem) = (guest.port(), self.netem());
        Ok(format!(
            "set -e\n\
             modprobe ifb numifbs=0\n\
             ip link show up{port} >/dev/null 2>&1 || ip link add up{port} type ifb\n\
             ip link set up{port} up\n\
             tc qdisc replace dev eth{port} root {netem}\n\
             tc qdisc replace dev eth{port} ingress\n\
             tc filter replace dev eth{port} parent ffff: protocol all prio 1 handle 1 matchall action mirred egress redirect dev up{port}\n\
             tc qdisc replace dev up{port} root {netem}\n"
        ))
    }
}

/// The router's script that lets nothing pass between two guests, broadcasts included.
pub fn partition(one: &Spec, other: &Spec) -> String {
    let (a, b) = (one.port(), other.port());
    format!(
        "set -e\n\
         nft add table bridge sandbox\n\
         nft 'add chain bridge sandbox split {{ type filter hook forward priority 0; }}'\n\
         nft add rule bridge sandbox split iifname eth{a} oifname eth{b} drop\n\
         nft add rule bridge sandbox split iifname eth{b} oifname eth{a} drop\n"
    )
}

/// The router's script that resets each connection from `from` to `to` once `bytes` have crossed.
pub fn cut_after(from: &Spec, to: &Spec, bytes: u64) -> String {
    let (a, b) = (from.address(), to.address());
    // The count is of a connection from its start, so the kernel has to have counted by then: a
    // connection that was open before is not cut.
    format!(
        "set -e\n\
         modprobe nf_conntrack\n\
         sysctl -qw net.netfilter.nf_conntrack_acct=1\n\
         nft add table ip sandbox\n\
         nft 'add chain ip sandbox cut {{ type filter hook forward priority 0; }}'\n\
         nft add rule ip sandbox cut ip saddr {a} ip daddr {b} ct bytes gt {bytes} meta l4proto tcp reject with tcp reset\n\
         nft add rule ip sandbox cut ip saddr {b} ip daddr {a} ct bytes gt {bytes} meta l4proto tcp reject with tcp reset\n"
    )
}

/// The router's script that ends TLS between `from` and `server` in the middle, with the
/// certificate that was put beside it, and writes down each request it relays.
pub fn intercept(from: &Spec, server: &Spec) -> String {
    let (a, b, name) = (from.address(), server.address(), server.domain());
    format!(
        "set -e\n\
         cat >/etc/nginx/nginx.conf <<'CONF'\n\
         user www-data;\n\
         events {{}}\n\
         http {{\n\
           log_format relayed '$time_iso8601 $remote_addr \"$request\" $status auth=\"$http_authorization\"';\n\
           access_log /var/log/nginx/relayed.log relayed;\n\
           client_max_body_size 0;\n\
           large_client_header_buffers 8 32k;\n\
           server {{\n\
             listen 8443 ssl;\n\
             http2 on;\n\
             ssl_certificate /etc/sandbox/tls/proxy.crt;\n\
             ssl_certificate_key /etc/sandbox/tls/proxy.key;\n\
             location / {{\n\
               proxy_pass https://{b}:443;\n\
               proxy_http_version 1.1;\n\
               proxy_ssl_verify off;\n\
               proxy_request_buffering off;\n\
               proxy_buffering off;\n\
               proxy_set_header Host {name};\n\
             }}\n\
           }}\n\
         }}\n\
CONF\n\
         systemctl restart nginx\n\
         nft add table ip sandbox\n\
         nft 'add chain ip sandbox divert {{ type nat hook prerouting priority -100; }}'\n\
         nft add rule ip sandbox divert ip saddr {a} ip daddr {b} tcp dport 443 redirect to :8443\n"
    )
}

/// The router's script that undoes every fault of this module.
pub const HEAL: &str = "\
nft flush ruleset
systemctl stop nginx
for port in 0 1 2 3 4; do
    tc qdisc del dev eth$port root 2>/dev/null
    tc qdisc del dev eth$port ingress 2>/dev/null
    ip link del up$port 2>/dev/null
done
conntrack -F 2>/dev/null
true
";

/// Puts `script` in place on the router.
pub fn apply(machine: &Machine, script: &str) -> Result<()> {
    let router = machine.guest("router")?;
    machine.root(&router, script)?;
    Ok(())
}

/// Ends TLS in the middle, under a certificate the client is told to trust or one it is not.
pub fn proxy(machine: &Machine, from: &Spec, server: &Spec, trusted: bool) -> Result<()> {
    let router = machine.guest("router")?;
    let authority = if trusted { "trusted" } else { "stranger" };
    let keys = machine.run.path.join("keys");
    machine.root(&router, "install -d -m 755 /etc/sandbox/tls")?;
    for end in ["crt", "key"] {
        let bytes = std::fs::read(keys.join(format!("{authority}-{}.{end}", server.name)))
            .doing("reading the proxy's certificate")?;
        machine.root_with(
            &router,
            &format!("cat >/etc/sandbox/tls/proxy.{end}"),
            &bytes,
        )?;
    }
    machine.root(&router, &intercept(from, server))?;
    Ok(())
}

/// Starts writing down every packet that crosses the router.
pub fn capture_start(machine: &Machine) -> Result<()> {
    let router = machine.guest("router")?;
    machine.root(
        &router,
        "set -e\n\
         systemctl reset-failed sandbox-capture 2>/dev/null || true\n\
         systemd-run --quiet --unit=sandbox-capture tcpdump -i segment -U -s 0 -Z root -w /data/capture.pcap\n\
         for _ in $(seq 100); do [ -s /data/capture.pcap ] && exit 0; sleep 0.05; done; exit 1\n",
    )?;
    Ok(())
}

/// Stops, and brings the packets to the host's side.
pub fn capture_stop(machine: &Machine) -> Result<Value> {
    let router = machine.guest("router")?;
    machine.root(&router, "systemctl stop sandbox-capture; sync")?;
    // Straight to a file, since a capture may be larger than what `get` moves.
    let bytes = machine
        .ssh(
            &router,
            crate::machine::As::Root,
            "cat /data/capture.pcap",
            &[],
            Duration::from_mins(5),
            false,
        )?
        .success(Reason::FaultFailed, "reading the capture")?
        .stdout;
    let dir = machine.run.path.join("capture");
    std::fs::create_dir_all(&dir).doing("making the capture directory")?;
    let next = std::fs::read_dir(&dir)
        .doing("listing the captures")?
        .count()
        + 1;
    let path = machine.state.claim(dir.join(format!("{next:03}.pcap")))?;
    std::fs::write(&path, &bytes).doing("writing the capture")?;
    Ok(json!({
        "file": machine.state.shown(&path),
        "bytes": bytes.len(),
        "whole": bytes.len() < crate::process::STREAM_CAP,
    }))
}

#[cfg(test)]
mod tests;
