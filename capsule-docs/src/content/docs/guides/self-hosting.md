---
title: Self Hosting
description: Running capsule-server on PostgreSQL and a filesystem blob store
audit: none
---

<!-- pre-release-only -->

:::caution[For testing only]
Capsule is closed for internal testing ([](/guides/getting-started/)). Run a server for throwaway data, on a network you
trust, with registration closed to strangers.
:::

You build the server from source. It stores only ciphertext and never decodes media.

## What you need

- **PostgreSQL 18**: the durable index (accounts, assets, quota) and the server's expiring state
  (sign-in sessions, upload sessions, rate counters). It is the only database the server uses, and
  it must run with its durability settings intact ([](#postgresql)).
- **A blob directory** (`BLOB_ROOT`) on **one POSIX filesystem** that honours `fsync` and shares file
  locks. It holds the blobs and, under `ledger/`, each owner's signed ledger, from which the index
  can be rebuilt ([](#blob-directory)).
- **A TLS-terminating reverse proxy** in front of the server that passes compression through
  untouched ([](#reverse-proxy)).
- **A synchronized clock** on the host, kept by authenticated time ([](#clock)).

### PostgreSQL

The server answers a write once its row commits, so a commit PostgreSQL acknowledges and then loses
can bring back a revoked session or accept a second-factor code twice. Keep:

- `fsync = on` and `full_page_writes = on`, the defaults;
- `synchronous_commit` at `on`, `local`, `remote_write` or `remote_apply`, never `off`;
- the data directory on storage that honours a flush. A disk write cache with no power-loss
  protection, or a virtual disk whose host ignores flushes, loses acknowledged commits on a power
  cut ([](/design/filesystem/server/)).

PostgreSQL may live on a different filesystem, disk or host from `BLOB_ROOT`.

### Blob directory

`BLOB_ROOT` is a contract with the filesystem
([](/design/filesystem/server/#blob-root-filesystem-contract)), laid out as in
[](/design/filesystem/server/#blob-store-layout):

- **One filesystem.** Finalization is an atomic rename, so the whole tree, `incoming/` included,
  cannot span volumes, datasets or Kubernetes PersistentVolumes.
- **`fsync` is honoured**, on files and on directories, before the server acknowledges a write.
- **File locks are shared** by every process that writes the tree. `serve` and `purge --apply` lock
  each owner's `ledger/<owner>/.lock` before appending
  ([](/design/filesystem/server/#concurrent-appenders)).
- **One `serve` per blob directory.** Upload chunks and finalization are claimed inside the serving
  process ([](/design/transfer/upload/)), so it locks `.server/lock` and a second `serve` on the tree
  refuses to start, on the same host or another. `gc`, `purge` and `scrub` may run beside it;
  `rebuild --apply` takes the same lock, so it needs the server stopped ([](#maintenance)).

| Concern       | Supported                                                                                       | Not supported                                                                                                                                                     |
| ------------- | ----------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Filesystem    | ext4, XFS and btrfs on local or block storage: a disk, RAID, LVM, iSCSI or a cloud block volume | SMB/CIFS shares; FUSE filesystems (sshfs, rclone mount, s3fs, gcsfuse); any object-store mount                                                                    |
| Flush         | Write barriers on, and storage that honours a flush                                             | A mount that disables write barriers; a virtual disk whose host ignores flushes                                                                                   |
| ZFS           | `sync=standard` (the default) or `sync=always`                                                  | `sync=disabled`, which acknowledges `fsync` without writing                                                                                                       |
| NFS           | NFSv4, or NFSv3 with its lock manager, exported `sync`                                          | Exported `async`, which acknowledges writes the NFS server has not stored; mounted `nolock`, `local_lock=flock` or `local_lock=all`, which keep locks to one host |
| Several disks | One filesystem over RAID, LVM, ZFS or btrfs                                                     | Pooling and union filesystems (mergerfs, Unraid user shares under `/mnt/user`): a rename between member disks is a copy, not an atomic rename                     |
| Containers    | A Kubernetes PersistentVolume or a container volume, on a filesystem supported above            | A container's own writable layer; a macOS or Windows host directory bind-mounted into a container VM. Use a volume inside the VM                                  |

`serve` refuses to start on a FUSE, SMB, 9P, VirtualBox shared or FAT filesystem, and where a trial rename or lock
does not behave. It cannot see the rest of the table: a wrong mount option, a disabled barrier, a disk that
lies about flushes. Starting is not proof that the directory is safe.

On Linux, `flock` over NFS is emulated with byte-range locks, which the lock manager shares between
hosts. With locking disabled, `serve` and `purge --apply` on different hosts can interleave their
appends to a ledger.

- **Run a power-cut drill before trusting the hardware.** No
  software check can see a disk, controller or hypervisor that acknowledges a flush it has not
  made. On the deployed hardware, upload while you
  cut power (not a clean shutdown), then boot and run `capsule-server scrub --deep`: every upload
  the server acknowledged must be intact
  ([](/design/filesystem/server/#blob-root-filesystem-contract)).
- **Leave free space**, and alert on it.
- **Watch the quarantine.** `scrub` reports its size.

### Reverse proxy

TLS terminates at the proxy, never at the server
([](/design/networking/#transport-security)). The server listens for plain HTTP and must be
reachable only from the proxy: on loopback, a private network or a pod network. Configure the
proxy to:

- accept request bodies of at least 16 MiB, the largest upload chunk;
- accept a request header line of 8 KiB and 16 KiB of headers in all, because a token carries a
  post-quantum signature of about 4.5 KB. The defaults of nginx, Caddy and Traefik allow it;
- stream request bodies to the server rather than buffering them;
- disable TLS early data (0-RTT), or forward it with the `Early-Data: 1` header so the server can
  refuse a write;
- apply no total-duration timeout to a request body, and an idle timeout longer than the
  server's stall bound, so a slow but steady chunk is never cut;
- **pass compression through.** The server decides which responses to compress and never
  compresses `application/octet-stream` ([](/design/networking/#compression)). The proxy passes
  Capsule's upstream responses through as the server sent them: it MUST NOT gzip or otherwise
  compress a response, MUST NOT decompress one or add, change or strip `Content-Encoding`, and MUST forward
  the client's `Accept-Encoding` unchanged. In nginx, keep `gzip off;` for the Capsule site, which
  overrides a `gzip on;` inherited from the distribution's `nginx.conf`. In Caddy, add no `encode`
  directive; in Traefik, attach no `compress` middleware.

HTTP/2 and HTTP/3 on the client side of the proxy are optional; clients fall back to HTTP/1.1.
Kernel TLS (kTLS) and NIC TLS offload, where you want them, are proxy settings (in nginx,
`ssl_conf_command Options KTLS;` with `sendfile on;`). The server's own TLS stack is used only for
the connections it opens: to an OpenID Connect provider and to federated peers. Those trust the
bundled Mozilla roots, not the host's certificate store. `OIDC_CA_BUNDLE` adds a private CA for the
provider, and `FEDERATION_PEER_CA_BUNDLES=alice.example=/etc/capsule/alice-ca.pem` adds one for that
peer alone.

If your own server's certificate comes from a private CA, each person points their client at the CA
file. In the CLI that is `CAPSULE_CA_FILE`, next to `CAPSULE_ENDPOINT`. It is trusted for that server
only. Clients follow no redirect to another origin, so give people the address the API answers at,
`https` included.

### Clock

The server judges time by its own clock, and several rules depend on that clock being right. It decides when deleted
photos are gone for good. The offset SHOULD stay within one second, and MUST stay within 30 seconds. A container reads
the host's clock, so synchronize the host.

**Use authenticated time.** Plain NTP carries no proof of who sent it, so anyone on the network path can move your
clock, and a clock moved forward purges trash that was still restorable. Network Time Security
([RFC 8915](https://www.rfc-editor.org/rfc/rfc8915)) authenticates each reply. [chrony](https://chrony-project.org)
has supported it since 4.0. systemd-timesyncd does not: it
[implements SNTP only](https://www.freedesktop.org/software/systemd/man/latest/systemd-timesyncd.service.html).

```text title="chrony.conf"
# Three operators, so that one wrong server is outvoted.
server <nts-server-1> iburst nts
server <nts-server-2> iburst nts
server <nts-server-3> iburst nts
minsources 2
# Never fall back to a source that is not authenticated.
authselectmode require
# Keep the keys, so a restart needs no new key exchange.
ntsdumpdir /var/lib/chrony
driftfile /var/lib/chrony/drift
makestep 1.0 3
```

- Pick NTS servers run by three different operators, and remove the distribution's `pool` lines.
- Allow outbound TCP 4460 for the key exchange, and UDP 123.
- Check it with `chronyc -N authdata`: every source shows `NTS` and a key length that is not zero.
- The key exchange is TLS, so a host whose clock is far wrong at first start can fail to validate the certificates. Set
  the clock by hand once ([chrony FAQ](https://chrony-project.org/faq.html#_using_nts)).

Past the bounds above:

| Offset       | What breaks                                                                                                                                                                                    |
| ------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Over 30 s    | Second-factor codes start failing: a code is accepted only within one 30 s step of the server's clock ([](/design/authentication/))                                                            |
| Over 5 min   | Federation stops in both directions: peers refuse this server's signed requests, hints and reports, and it refuses theirs ([](/design/federation/))                                            |
| Clock ahead  | Trash is purged before its retention window ends, and a restore made in time is refused ([](/design/organization/deletion/#retention)). Sessions, share links and upload sessions expire early |
| Clock behind | Expired sessions, share links and counters stay valid for longer than configured                                                                                                               |
| Gross        | Clients refuse custody receipts whose `received_at` is implausible ([](/design/transfer/durability/))                                                                                          |

Start `serve` only once the clock is synchronized. Under systemd, order it after
`time-sync.target` with `chrony-wait.service` enabled. A virtual
machine restored from a snapshot resumes with the snapshot's clock: let chrony step it before `serve`
starts. `makestep` steps only in the first three updates, so restart chrony after a restore.

`serve` refuses to start when its clock is more than five minutes behind the newest instant it has
recorded, and names both. It cannot detect a clock that is ahead, which looks the same as a server that
was stopped. While it runs, a backward step of more than a second is logged at `ERROR`.

**Purge only on a synchronized clock.** What `purge --apply` removes cannot be brought back. Order the
job after `time-sync.target` as well: a timer that catches up on a missed run starts it right after
boot, when the clock may still be wrong. After a long shutdown, check the clock yourself before the
first purge (`chronyc tracking`).

`purge` compares how far the clock moved since the last `purge --apply` with how long the host was up.
When they differ by more than a minute, it purges nothing, says so at `ERROR` and exits non-zero. A
corrected clock, a paused virtual machine and a restored snapshot can all cause it:

1. Check the clock. If it is wrong, correct it and run the purge again.
2. If the clock is right now, run the purge once with `CLOCK_ACKNOWLEDGE_PURGE` set to the instant that the message
   names. It works for that instant only.

The first purge after a boot, or on another host, has nothing to compare with: it runs and logs a warning.

## Hardware

These figures are for one node running the server and PostgreSQL together. They are sizing
guidance derived from what the server does, not benchmarks.

The server's work is light, so most of the hardware budget should go to **storage**. It hashes
each chunk with SHA-256 as it arrives and re-hashes at finalize and during `scrub --deep`. It
verifies the client's hybrid signature (Ed25519 and ML-DSA-65) at finalize, signs receipts the same
way, and runs Argon2id once per password login (about 19 MiB each). It never decodes, resizes or
transcodes media, never encrypts or decrypts, and leaves TLS to the reverse proxy. An upload's body
is never buffered beyond one chunk, so memory does not grow with file size.

|                    | Minimum                                              | Recommended                                                                                      |
| ------------------ | ---------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| **CPU**            | 2 cores, x86_64 or arm64                             | 4 cores. SHA-2 instructions (SHA-NI on x86_64, the Armv8 crypto extensions) speed up hashing     |
| **RAM**            | 2 GB                                                 | 4 to 8 GB. More helps PostgreSQL's cache on a large library, but storage pays back first         |
| **System storage** | SSD, 10 GB free                                      | SSD or NVMe for PostgreSQL                                                                       |
| **Blob storage**   | Your library's size, plus room for uploads in flight | Redundant disks (mirror, RAID or ZFS) sized for several years of growth. Spinning disks are fine |
| **Network**        | 10 Mbit/s upstream                                   | Gigabit on the LAN, and 50 Mbit/s or more upstream if devices sync from outside it               |
| **Power**          | —                                                    | A UPS, so a power cut does not interrupt PostgreSQL mid-write                                    |

- **`BLOB_ROOT` stays on one filesystem.** The whole tree, `incoming/` included, must be one
  filesystem, so it cannot be split across an SSD and a disk array or across two ZFS datasets. Put
  it all on the array.
- **Give PostgreSQL the memory the server does not use.** Every authenticated request reads its
  session from PostgreSQL and every upload chunk records its range there, so its cache serves the
  request path as well as the library index. Sessions, upload sessions and counters are small, and
  the server deletes them once expired.
- **Upstream bandwidth is the limit for remote devices.** A phone outside your network uploads at
  your connection's _download_ speed, but every fetch of a preview or original leaves at your
  _upstream_ speed. A chunk is cut only when it stops arriving, never for taking long, and a client
  sizes its chunks to finish in a short target time at the speed it measures, so a slow link uploads
  at its own rate. Keep the server's stall bound (`CHUNK_STALL_TIMEOUT_SECONDS`) below your proxy's idle timeout, so the server
  answers a stalled chunk before the proxy cuts it.
- **Size the disks for originals, not derivatives.** Derivatives are a small fraction of a
  library of RAW files and video. The server keeps each blob once, as the client encrypted it.
- **Users add bandwidth, not compute.** Thumbnails, organization and search run on the clients.
  More people browsing means more bytes served, but little more CPU or RAM.

`capsule-server/compose.yaml` runs Postgres with the right settings for local use
(`mise run serve-deps`). Its credentials are for development only.

## Build

```sh
cargo build --release -p capsule-server -p capsule-server-migration
```

The binaries link glibc and need nothing else installed. Run them as an unprivileged user whose
only writable path is `BLOB_ROOT`, the same shape the container image below enforces.

## Container image

<!-- pre-release-only -->

:::caution
No image is published yet: the first is published with the first release. Until then,
`mise run build-image` builds it from source.
:::

The image is `ghcr.io/capsulsaurus/capsule-server`. Run it with a read-only root, no capabilities
and one writable volume; the units and manifests under
[`deploy/`](https://github.com/Capsulsaurus/Capsule/tree/master/deploy) do, for Podman 5
Quadlet and Kubernetes.

- **Tags:** `X.Y.Z` names one release and never moves. `X.Y` follows its patch releases. There is
  no `X` and no `latest`, because an upgrade across a minor release takes a migration
  ([](#migrate-then-start)). A pre-release has only its exact tag.
- **Base:** the smallest distroless glibc image without OpenSSL
  (`gcr.io/distroless/base-nossl`, tag `nonroot`), on the newest Debian release distroless builds,
  pinned by digest, plus `libgcc_s` from the same release. It holds no shell and no package manager.
  The server uses no system TLS library, certificate store or time-zone data.
- **Architectures:** one multi-arch image for `linux/amd64` and `linux/arm64`, each built natively
  for its glibc target. Builds are not tuned to one CPU; hashing picks SHA-NI or the Armv8 crypto
  extensions at run time.
- **Contents:** `capsule-server` (the entrypoint, `serve` by default) and
  `capsule-server-migration`, from the same build, with the licence and notice under
  `/usr/share/doc/capsule/`.
- **User:** non-root, UID and GID 65532. The container needs no Linux capabilities: drop them all
  and set `no-new-privileges`.
- **Read-only root filesystem.** The server writes only under `BLOB_ROOT`, so mount the blob
  directory as the one writable volume, owned by UID 65532, and mount the root read-only. The image
  declares no volume and sets no `BLOB_ROOT`: a container with none configured refuses to start
  rather than write to its own layer.
- **Configuration** is the same environment as everywhere ([](#configure)). Secrets are environment
  variables too, set from the platform's own secret store: `secretKeyRef` on Kubernetes,
  `Secret=…,type=env` in Quadlet. There is no second, file-based form.
- **Listener:** the image sets `SERVER_HOST=0.0.0.0` and `SERVER_PORT=3000`. Publish the port only
  to the reverse proxy ([](#reverse-proxy)).
- **Logs** go to stderr: the image sets `RUST_LOG=info` and `LOG_FORMAT=json`, which the server
  follows. The migrator logs text.
- **Stopping:** `serve` drains on `SIGTERM` for `SHUTDOWN_TIMEOUT_SECONDS` (25), then waits up to
  5 s for activity writes, so give it a stop timeout of 45 s. A signal during boot stops it at
  once, and a second signal ends the drain. It exits non-zero when the drain did not
  finish. An upload cut by a stop resumes from the server's committed ranges.
- **One replica.** Run exactly one `serve` per blob directory ([](#blob-directory)). On Kubernetes,
  use one replica with the `Recreate` update strategy: a rolling update starts the new server
  while the old one still serves.
- **Migrations** run from the same image tag before `serve` starts, as a Job, an init container or
  a one-shot unit: `capsule-server-migration up` ([](#migrate-then-start)). A second run started
  beside it waits, then finds nothing left to do.
- **Upgrades** stop the old server before the migration runs: scale the Deployment to 0, or stop the
  unit, after taking a backup. The old server then never runs on a newer schema.
- **Maintenance** commands run from the same image, as the same user, on the same volume, as
  CronJobs or timers ([](#maintenance)). The examples run `scrub` and leave `gc` and `purge` for you
  to turn on once the clock is synchronized and backups work, because both delete.
- **Health:** `/livez` answers a `GET` while the process serves and checks nothing else, for a
  liveness probe. `/readyz` answers `200` while PostgreSQL responds, its schema is one the binary
  serves and `BLOB_ROOT` is writable, and `503` otherwise, for a readiness probe. An evaluation is
  shared for a second and cut at two, and the log, never the response, says what failed. Both sit
  outside `/v1`, so a probe does not depend on the protocol version, and neither needs to be
  reachable through the proxy. The image has no HTTP client, so its own health check runs
  `capsule-server healthcheck`, which calls `/livez` on the local listener. `podman build` and the
  OCI format drop that check, so a Quadlet unit names it in `HealthCmd=`.
- **Verifying a pull:** each release attests its provenance and, per architecture, an SPDX SBOM.

  ```sh
  gh attestation verify oci://ghcr.io/capsulsaurus/capsule-server:X.Y.Z --repo Capsulsaurus/Capsule
  ```

- **Clock:** the container reads the host's clock; synchronize the host ([](#clock)).

**Idle footprint.** Measured once, on an x86_64 Linux machine with Podman, a few minutes after
start with no accounts and no traffic, as proportional set size: the server 39 MB, and PostgreSQL 18
with `shared_buffers=32MB` 43 MB. It is a floor for an empty library, not a size to provision:
[](#hardware) is the sizing guidance.

## Configure

Configuration is environment only. `capsule-server/.env.example` is a starting template, and this
page names the variables an operator must decide. A durable server refuses to start (exit 2),
naming every missing variable at once, without:

| Variable               | Purpose                                                                                                                 |
| ---------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `DATABASE_URL`         | PostgreSQL connection                                                                                                   |
| `BLOB_ROOT`            | Blob directory                                                                                                          |
| `JWT_ED25519_DER`      | Base64 Ed25519 key. Both halves of the signatures on session tokens and to peers come from it                           |
| `ATTESTATION_KEY_SEED` | Base64 seed that signs custody receipts; must be independent of the token key                                           |
| `ACCOUNT_SECRET_KEY`   | 32 random bytes in base64, which seal second-factor secrets in the database and sign device tokens; independent of both |
| `QUOTA_HARD_LIMIT`     | What one account may store, such as `100GiB`, or `unlimited`. Not needed when passwords are disabled                    |

- **Guard the token key above all.** The database holds no bearer secret, so a leaked database
  or backup yields no session on its own; `JWT_ED25519_DER` is what turns such a leak into every
  live session (:rule[design/sessions#T4]). Refresh-token reuse detection
  ([](/design/sessions/#token-lineage-and-reuse)) does not help against it, because a holder
  of the key mints tokens rather than replaying them. Keep it in your secret store, never in the
  database or in the backups of it, and rotate it after a suspected leak, which signs every device
  out.

- **Never lose `ACCOUNT_SECRET_KEY`.** Nobody with an authenticator can finish a sign-in without it, and it
  cannot be rotated. It protects second factors from whoever copies the database or a dump of it, so keep it apart
  from both.

- **Never lose `ATTESTATION_KEY_SEED`.** Clients trust the key it makes, and follow you to another
  only when this one signs it in.

Two more have defaults that suit only a server on your own machine, and `serve` does not warn about them:

| Variable        | Set it to                                                                                                                     |
| --------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `SERVER_DOMAIN` | The public name, such as `capsule.example`. It is the identity in every published record and in authenticator apps            |
| `API_BASE_URL`  | The public address of the API, with `/v1`, such as `https://capsule.example/v1`. Clients read their sign-in addresses from it |

`SYNC_CURSOR_MAC_KEY` is derived from `JWT_ED25519_DER` when unset, so rotating the token key also
invalidates outstanding sync cursors unless you set it explicitly. Federation is off unless
`FEDERATION_ENABLED=true` and `FEDERATION_URL` are set; leave it off.

### Storage limits

`QUOTA_HARD_LIMIT` bounds each account. Anyone who can register can fill a disk that has no limit, so
`unlimited` is a value you have to write, and the log repeats it at every start. Clients warn at
`QUOTA_SOFT_LIMIT` (80% of the hard limit unless set), and `QUOTA_GRACE_DAYS` (14) is how long an
account past its hard limit may still change metadata. Deleting always works.

```sh
capsule-server quota set-limit USER_ID --hard 500GiB
capsule-server quota clear-limit USER_ID
```

`BLOB_RESERVE` is free space on the blob volume that uploads may not use, by default the larger of 2%
of the volume and 4 GiB. Below it new uploads wait, while uploads already received finish and deleting
still works. On a volume smaller than that, set it lower or nothing can be uploaded.

### Reverse proxy addresses

Name your reverse proxy so the per-source rate limits see the client rather than the proxy.

| Variable               | Meaning                                                                                                                                 |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `TRUSTED_PROXIES`      | Comma-separated addresses and CIDR networks (`10.0.0.0/8`). A network of `/0` is refused, because it would believe every sender.        |
| `TRUSTED_PROXY_HOPS`   | Trusts that many forwarding hops nearest the server, whatever their address.                                                            |
| `TRUSTED_PROXY_HEADER` | The one forwarding field the server reads: `x-forwarded-for` (the default) or `forwarded` (RFC 7239). Any other value refuses to start. |

Unset, no forwarding header is believed. That is safe, but every client behind the proxy then
shares one budget for password sign-in, registration, share links and guest uploads
([](/design/rate-limits/#what-is-enforced)). The server logs a warning when it sees a forwarding
header while trusting no hop. The opposite mistake is worse: trusting a hop that does not append
the client's address lets every client pick its own rate-limit key. The field `TRUSTED_PROXY_HEADER` does not name is ignored whoever sends
it, so a client cannot choose its own rate-limit key by sending one that your proxy passes on. Name
the field your proxy appends to. With the default, have your proxy append the address it saw to
`X-Forwarded-For`, as nginx does with:

```nginx
proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
```

Set `TRUSTED_PROXY_HEADER=forwarded` only if your proxy appends its own element to `Forwarded`
and does not write `X-Forwarded-For`.

A share link anyone can open spends your upstream. The server serves at most
`SHARE_SOURCE_GIB_PER_HOUR` (default 4) to one viewer's address and `SHARE_LINK_GIB_PER_HOUR`
(default 16) through one link, in whole GiB, and then answers `429` until the hour is over.

A session lasts `SESSION_TTL_DAYS` (default 180) without an access-token issuance, and never
longer than `SESSION_HARD_CAP_DAYS` (default 365) from sign-in. The server refuses to start if
either is zero or negative, or if the cap is shorter than the window. See
[](/design/authentication/#session-expiry-and-revocation).

### Single sign-on

If you run an identity provider, make it the only way to sign in. Do it before anyone has an account if
you can. Accounts that already exist must each be linked to their owner's provider identity, or their
owners are locked out ([](/design/oidc/#provider-only-deployments)):

```sh
capsule-server account link --email ada@example.org --issuer https://idp.example.org --subject 7f3a…
```

`--subject` is the provider's stable id for the person. A sign-in that was refused because the address is
taken logs it. If the provider moved to a new address and kept its users, move every link at once with
`capsule-server account rewrite-issuer --from <old> --to <new>`. Both commands need `DATABASE_URL` and
`--blob-root`, print what they would do, and write only with `--apply`.

| Variable                       | Set it to                                                                                                    |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------ |
| `OIDC_ISSUER`                  | The provider's issuer address, exactly as its discovery document gives it                                    |
| `OIDC_CLIENT_ID`               | The one client you registered for Capsule                                                                    |
| `OIDC_ALLOW_LOOPBACK_REDIRECT` | `true` if anyone uses the CLI. Register `http://127.0.0.1/callback`, for any port                            |
| `OIDC_REDIRECT_URL`            | The web client's address followed by `/login/oidc-callback`, if anyone uses it. Register the same address    |
| `OIDC_CLIENT_SECRET`           | The secret, if the client is confidential. It is a secret like the four above, and never goes in a ConfigMap |
| `PASSWORD_AUTH_DISABLED`       | `true`. `serve` then refuses to start without a provider                                                     |

With neither redirect set, the server starts and **no browser can sign in**: only `capsule auth login --oidc --device`
works, if the provider offers the device grant. The provider must also support `max_age` and put `auth_time` in its
ID tokens, as OpenID Connect requires. With one that does not, people can sign in, but adding a device by code is always
refused. Which client type to register, and what to set at the provider, is in
[](/design/oidc/#what-the-operator-sets-today).

With single sign-on, set the second factor at the provider instead of in Capsule.

### Helping someone back in

These commands need `DATABASE_URL` and `--blob-root`, and no key. Name the account with `--email` or `--user`. Each
prints what it would do and writes only with `--apply`. The account's owner sees each one in their activity log.

- `capsule-server account remove-second-factor --email ada@example.org`: for someone who lost their
  authenticator app. It also signs them out everywhere. Be sure who is asking, because their password alone is
  enough afterwards.
- `capsule-server account revoke-sessions --email ada@example.org`: signs one person out everywhere, for a lost
  device or somebody who has left. They can sign in again unless you also disable them at your identity provider.
  With `--all` instead of `--email` it signs everybody out.

### Reports, suspensions and takedowns

These commands need `DATABASE_URL` and `--blob-root`. Each act prints what it would do and carries it out only with
`--apply`, which also needs the server's `ATTESTATION_KEY_SEED`: the act is signed into the record the account
reads. `--reason` goes into that record, so leave it out where you may not say why.

- `capsule-server moderation reports` lists the reports other servers filed. A report names a content hash.
- `capsule-server moderation holders <hash>` lists every photo with those bytes, with its owner and album.
- `capsule-server moderation hold <asset-id>` stops serving one photo, and `--legal` marks it as a legal duty. It
  lists the other photos with the same bytes and leaves them as they are: decide each one.
  `release <asset-id>` serves it again. The hold itself deletes nothing, but it does not keep the bytes either, with
  or without `--legal`: when the owner deletes the photo, `purge` removes it once its time in the trash ends. If you
  must preserve it, copy the blob first. A hold that keeps the bytes is not built
  ([#1718](https://github.com/Capsulsaurus/Capsule/issues/1718)).
- `capsule-server moderation suspend --email ada@example.org` stops an account from adding and sharing. It keeps
  reading, deleting and signing out. `reinstate` lifts it, and the record keeps both.

## Migrate, then start

`serve` never migrates and refuses a database schema older than the binary. Run migrations first,
on every upgrade:

```sh
DATABASE_URL=… capsule-server-migration up
capsule-server serve
```

`serve` logs to stderr and prints `listening on <url>` to stdout. Do not use `--memory` in
production: it keeps everything except blobs in process memory.

## Maintenance

Schedule these one-shot commands (cron or a timer). They need `DATABASE_URL` and `--blob-root`, and
default to a dry run:

- `capsule-server gc --apply`: reclaims unreferenced blobs after a grace window and deletes
  expired sessions, upload sessions and counters. Run it regularly even when storage is not tight.
  It needs the server's `ATTESTATION_KEY_SEED` to verify the owner ledgers. While one does not
  verify, or the key is missing, it reclaims no blob, names the ledger and **exits non-zero**.
- `capsule-server purge --apply`: hard-purges soft-deleted assets whose retention has elapsed. It
  also needs the server's `ATTESTATION_KEY_SEED`, because each purge is signed into the
  owner ledger ([](/design/filesystem/server/#the-owner-ledger)) first, and refuses without it. It
  exits non-zero when the ledger could not record a purge; that asset is kept for the next run. It
  purges nothing and exits non-zero when the clock jumped since the last run ([](#clock)).
- `capsule-server scrub [--deep]`: checks the index against the blob store. It **exits non-zero on
  any finding**, so alert on that ([](/design/filesystem/maintenance/#server-side-integrity-scrub)).
  With `--deep` it also reads stored bytes back from the disk. Run it daily: each run goes on where
  the last one stopped and reads up to `--budget` bytes, or more when it would otherwise not read
  every blob within 30 days. A blob that is damaged or missing is recorded as lost, its bytes are
  set aside, and a device that still holds the photo uploads it again at its next `capsule push`.
- `capsule-server doctor --json`: says what is wrong, who has to act and what to run, and changes
  nothing. Run it every hour and alert on any exit status but 0. It exits 1 on a finding, 2 when the
  configuration is refused, and 3 when nothing was found but a check could not run or was cut short.
  It also reports a job above that has stopped running. On a new server, and after an upgrade from a
  version that did not record its jobs, it reports each job until that job has succeeded once. Give it the `ATTESTATION_KEY_SEED` that `gc` needs, or it reports every
  signed ledger as one it cannot verify.
- `capsule-server quarantine`: lists what was set aside, how long ago, and whether an asset still
  needs it. `--apply` deletes what it lists, and `--older-than-days` narrows both. `gc --apply`
  deletes the damaged copy of a photo by itself 30 days after a device uploaded it again.

After restoring a backup or losing the database, rebuild the index from the owner ledgers under
`BLOB_ROOT` ([](/design/filesystem/server/#rebuild)). Set `ATTESTATION_KEY_SEED` on the host so it
verifies the ledgers' signatures.

1. `capsule-server rebuild` compares the index with the ledgers.
2. With `serve` stopped, `capsule-server rebuild --apply` restores the rows the index lacks. It
   never overwrites a row the index holds. It re-anchors a ledger that lost its tail, after which
   the server writes to that owner again. A photo that the moderation record still holds comes back held, and the
   report names it. If it names one that is served although the record holds it, place the hold again with
   `capsule-server moderation hold <asset-id> --apply`.
3. If the report says a ledger was rewritten, the server refuses that owner's writes until you have
   investigated and run `capsule-server rebuild --apply --accept-rewrites`.
4. If the report says an entry does not verify under its key, check that `ATTESTATION_KEY_SEED` is
   the server's own. If it is, the ledger was damaged, or an earlier build signed it: before the
   first release, a new build may refuse what an older one signed. The rebuild restores nothing after
   that entry, but the photos behind it are still in `BLOB_ROOT`, and `gc` deletes no blob until every
   ledger verifies. Restore the ledger from a backup, or go back to the build that signed it.
5. If you have neither, `gc` prints a line for that ledger with the option that accepts the break:
   `capsule-server gc --apply --accept-ledger-break OWNER@N`. Photos recorded after entry N that the
   database does not hold are then given up, and `gc` deletes their blobs. Take a copy of `BLOB_ROOT`
   first. Pass the option on every run: the server does not store it. A lost `ATTESTATION_KEY_SEED`
   leaves every ledger it signed in this state, so back the seed up.

A server that applied lifecycle ops (delete, restore, metadata update, derivative, replace) before
it recorded their blobs' sizes holds those references at size 0. Run
`capsule-server repair-sizes` once to list them, then `capsule-server repair-sizes --apply` to fill
each size in from the blob store.
It is safe beside a running `serve`, and each repaired asset is sent to clients again. It exits
non-zero when a blob is missing or empty and leaves that reference as it was.

### Rotating the attestation key

Clients trust the first key they see and accept a new one only when the old one signed it in. To
replace the key without breaking that:

1. Make a new seed: `openssl rand -base64 64 | tr -d '\n'`.
2. With the server's environment and the new seed in `ATTESTATION_KEY_NEXT_SEED`, run
   `capsule-server rotate-attestation-key > attestation-keys.json`. It changes nothing.
3. Set `ATTESTATION_KEY_HISTORY` to that file's path, and `ATTESTATION_KEY_SEED` to the new seed, for
   `serve` and for the maintenance commands, and restart. The file holds public keys only. Keep it: a
   server that stops publishing a key its clients trust is refused.

Once every host runs on the new seed, destroy the old one. If you lost the seed, no key can sign the
next one in. Add an entry for the new key to the history without a `succession`, and give each user its
`key_id`. They run `capsule server-keys --library PATH --trust KEY_ID`.

## Backups

Durable state is PostgreSQL plus `BLOB_ROOT` (blobs and `ledger/`); back up both, together. The
database also holds sign-in sessions and in-flight upload sessions, so a restore keeps users signed
in. Keep the key variables above in your secret store too: they are not in the
database, and the server's signing and attestation identity depends on them.

Take the database first, then the blobs:

```sh
pg_dump --format=custom --file=capsule.dump "$DATABASE_URL"
rsync -a "$BLOB_ROOT"/ backup/blob-root/
```

`serve` may keep running. A blob is on disk and its ledger entry appended before the index row that
names it commits, so a blob copy taken after the dump holds every blob the dump references, and
possibly writes the dump missed. Do not run `gc --apply` or `purge --apply` while the backup runs:
either can remove a blob the dump still references.

The rebuild below restores the assets uploaded between the dump and the blob copy, because it adds
every row the index lacks. It never changes a row the dump already holds, so a delete, restore or
metadata edit made to an older asset in that window is not applied. A rebuild reports such a change
as a row that differs (and exits non-zero) only when it changed the asset's blobs; a delete or
restore goes unreported. When a backup must capture every change, stop `serve` while you take both
halves. If a restore reports rows that differ and the old host still runs, take the backup again
that way.

### Restoring onto a new host

1. Start an empty PostgreSQL, and set the same `JWT_ED25519_DER`,
   `ATTESTATION_KEY_SEED` and `ACCOUNT_SECRET_KEY` as the old host.
2. Restore the database. The dump carries the schema and its migration record, so do not run
   `capsule-server-migration up` first:
   `pg_restore --no-owner --exit-on-error --dbname "$DATABASE_URL" capsule.dump`.
3. Copy the blob directory back to `BLOB_ROOT`, on one filesystem.
4. With `serve` stopped, run `capsule-server rebuild` and read its report. It lists the assets
   uploaded after the dump; `capsule-server rebuild --apply` restores them with the sequence
   numbers they had, so clients' sync cursors stay valid.
5. Run `capsule-server scrub --deep`. It should report nothing; it exits non-zero on any finding.
6. Start `serve`. Sessions come back with the database, so a client signed in at the dump stays
   signed in unless its session has since expired. Before it listens, `serve` discards every
   unfinished upload session whose staged file under `BLOB_ROOT` was not restored, and deletes
   every staged file with no session; a client whose upload was discarded starts that file again.
   Clients resume syncing where they stopped.

If the database is lost and there is no dump, migrate an empty database and run
`capsule-server rebuild --apply` over the blob directory. It restores every asset row from the
owner ledgers. Accounts, published device directories, album membership and share links are in
the database only, and a rebuild does not restore them. Neither does it restore moderation: without the dump, a photo
you had taken down is served again until you place the hold once more, so keep a list of held asset ids.

Rehearse this before you trust real data to it, for example by checking with `capsule restore` that
every original comes back byte for byte. `capsule-e2e/tests/backup_restore_drill.rs` runs the same
steps against containers (`mise run test-rust-containers`).
