//! Puts a build on a guest (rule U1). `mise-tasks/sandbox` has made it from a git revision.

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{Context as _, Failure, Reason, Result};
use crate::guest::{Role, SPECS, Spec};
use crate::machine::{As, Build, Machine, hash_file};

/// Which programs a guest of each kind runs, and where they go.
fn programs(role: Role) -> (&'static str, &'static [&'static str]) {
    match role {
        Role::Server => (
            "/data/server/bin",
            &["capsule-server", "capsule-server-migration"],
        ),
        Role::Client => ("/data/home/bin", &["capsule"]),
        Role::Router => ("", &[]),
    }
}

/// The settings that make a client use `server`, for every session of its person.
fn client_environment(server: &Spec) -> String {
    format!(
        "PATH=/data/home/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n\
         LANG=C.UTF-8\n\
         CAPSULE_ENDPOINT=https://{}\n\
         CAPSULE_CA_FILE=/etc/sandbox/tls/authority.crt\n",
        server.domain()
    )
}

/// Installs `revision` on `guest`. A server is set up at its first install, migrated and started;
/// a client is pointed at `server`. Doing it again with another revision is an upgrade, or a
/// downgrade: data stays as it is.
pub fn install(
    machine: &mut Machine,
    guest: &Spec,
    revision: &str,
    server: &Spec,
    start: bool,
) -> Result<Value> {
    let (to, names) = programs(guest.role);
    if names.is_empty() {
        return Err(Failure::new(
            Reason::Usage,
            "nothing is installed on the router",
        ));
    }
    if guest.role == Role::Server {
        machine.root(guest, "install -d -o person -g person /data/server")?;
    }
    let from = machine.state.path("builds").join(revision);
    let mut binaries = BTreeMap::new();
    for name in names {
        let path = from.join(name);
        let bytes = fs::read(&path).map_err(|_| {
            Failure::new(
                Reason::Unknown,
                "that revision is not built: `install` through mise builds it",
            )
        })?;
        let script = format!(
            "set -e; install -d {to}; cat >{to}/{name}.new; chmod 755 {to}/{name}.new; sync {to}/{name}.new; mv {to}/{name}.new {to}/{name}; sync {to}"
        );
        machine
            .ssh(
                guest,
                As::Person,
                &script,
                &bytes,
                Duration::from_mins(3),
                false,
            )?
            .success(Reason::Internal, "copying a binary")?;
        binaries.insert((*name).to_owned(), hash_file(&path)?);
    }
    let build = Build {
        revision: revision.to_owned(),
        binaries,
    };
    machine
        .record
        .guests
        .entry(guest.name.to_owned())
        .or_default()
        .build = Some(build.clone());
    machine.save()?;

    let keys = machine.run.path.join("keys");
    let key = |name: String| fs::read(keys.join(name)).doing("reading a certificate");
    machine.root(guest, "install -d -m 755 /etc/sandbox/tls")?;
    machine.root_with(
        guest,
        "cat >/etc/sandbox/tls/authority.crt",
        &key("trusted.crt".to_owned())?,
    )?;
    if guest.role == Role::Server {
        for end in ["crt", "key"] {
            machine.root_with(
                guest,
                &format!("cat >/etc/sandbox/tls/server.{end}"),
                &key(format!("trusted-{}.{end}", guest.name))?,
            )?;
        }
        machine.root(
            guest,
            "ln -sf ../sites-available/capsule /etc/nginx/sites-enabled/default && systemctl enable -q nginx && systemctl restart nginx",
        )?;
        let other = SPECS
            .into_iter()
            .find(|spec| spec.role == Role::Server && spec.name != guest.name)
            .expect("there are two servers");
        run(
            machine,
            guest,
            // The keys and settings an operator wrote are on the disk before any fault begins. What
            // an upgrade writes is not flushed here, so that a cut can take it.
            &format!(
                "[ -f /data/server/server.env ] || {{ sandbox-server init {} {} && sync; }}",
                guest.name, other.name
            ),
        )?;
        if start {
            start_server(machine, guest)?;
        }
    } else {
        machine.root_with(
            guest,
            "cat >/etc/environment",
            client_environment(server).as_bytes(),
        )?;
    }
    Ok(json!({ "guest": guest.name, "build": build }))
}

fn run(machine: &Machine, guest: &Spec, script: &str) -> Result<()> {
    machine
        .ssh(
            guest,
            As::Person,
            script,
            &[],
            Duration::from_mins(5),
            false,
        )?
        .success(Reason::Internal, script)?;
    Ok(())
}

/// Migrates and starts a server, and waits until it answers.
pub fn start_server(machine: &Machine, guest: &Spec) -> Result<()> {
    run(machine, guest, "sandbox-server start")?;
    wait_for_server(machine, guest)
}

/// Waits until a server answers on its own port.
pub fn wait_for_server(machine: &Machine, guest: &Spec) -> Result<()> {
    run(
        machine,
        guest,
        "for _ in $(seq 300); do (exec 3<>/dev/tcp/127.0.0.1/3000) 2>/dev/null && exit 0; sleep 0.2; done; tail -5 /data/server/server.log >&2; exit 1",
    )
}

#[cfg(test)]
mod tests;
