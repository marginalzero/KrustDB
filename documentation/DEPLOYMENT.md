# Running KrustDB on premises and in the cloud

KrustDB can run as a single-writer service with a local data directory. The native package workflow targets Linux on x86-64 and ARM64, and macOS on Apple Silicon. Linux packages are intended for private servers, 64-bit Raspberry Pi OS, WSL2 and cloud VMs. [Qualification results](roadmap/QUALIFICATION.md)

## What ran

On an Apple Silicon Mac, I built the release server with Rust 1.91.1, started it with a durable log on loopback, and wrote two acknowledged updates through the q IPC client from `db_tests`. A second process opening the same log failed with “already open by another writer.” After killing the server with SIGKILL and restarting it, the client read the expected value of 42. The log inspector reported two records and no damage. An offline copy of the data directory also restored 42 from a different path. This exercised process death with a small log on one Mac. Power loss, large databases, other architectures, and cloud volume restores need separate tests.

On Ubuntu 24.04 ARM64, a packaged systemd service preserved the value 140 through process death and a full guest reboot. It refused a second writer. A second clean VM restored 140 from a detached ext4 volume with the backup and checksummed package. The release package workflow builds and checks tarballs for both Linux architectures. The latest host-specific test counts and revisions are recorded in the qualification report. [Package workflow](../.github/workflows/packages.yml) · [Qualification results](roadmap/QUALIFICATION.md)

The Linux x86-64 executable at `fd0de36` ran under QEMU user-mode emulation on an ARM64 guest. It passed 6,132 of 6,223 catalog cases and all 33 portable cases. An independently linked x86-64 C client and extension ran successfully. Separate x86-64 processes created and restored a backup containing 140. Native x86-64 disk durability and reboot behavior still need qualification.

## On-premises options

| Target | How to run it | What to qualify |
| --- | --- | --- |
| Raspberry Pi | Start with a Pi 4 or 5, Raspberry Pi OS Lite 64-bit, an ARM64 binary, `systemd`, and an SSD for the data directory. | Test on a physical Pi. Measure peak resident memory during replay and checkpoint, free space during a splayed update, recovery time, and durable-write latency. Power-cycle a disposable dataset and check acknowledged writes. [Raspberry Pi OS images and supported hardware](https://www.raspberrypi.com/software/operating-systems/) |
| Linux desktop or server | Run the Linux ARM64 or x86-64 binary under a dedicated service account. Set a fixed working directory and start after the data disk mounts. | Test the packaged binary on the oldest supported distribution, record its shared-library dependencies, and verify reboot with the data disk both present and missing. |
| macOS | Run the Apple Silicon binary directly. A per-user `launchd` agent suits a desktop. A system daemon suits a Mac that must serve before login. | Package the tested binary, test restart before login for the daemon, and sign and notarize the distributed build. Intel Macs need a separate build and test. [Apple’s launchd guide](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html) |
| Windows desktop | Use WSL2 with a Linux distribution. Keep the database in its Linux filesystem, e.g. `/var/lib/krustdb`. Windows clients can normally connect through `localhost`. | Verify from a Windows IPC client. For unattended operation, test Windows reboot, logout, and WSL lifetime. A Linux VM configured to boot with the host is the simpler always-on option. Microsoft notes that systemd services alone do not keep WSL alive. [WSL filesystems](https://learn.microsoft.com/en-us/windows/wsl/filesystems) · [Networking](https://learn.microsoft.com/en-us/windows/wsl/networking) · [Service lifetime](https://devblogs.microsoft.com/commandline/systemd-support-is-now-available-in-wsl/) |

**Native Windows needs engine work.** The Windows backend uses an exclusive OS file lock and checks volume and file IDs when acquiring a writer lock. Directory operations open and rename files relative to a pinned handle. Writers reopen that handle with write access to flush metadata. The Windows job in the package workflow tests cross-process contention and publication after the directory path has been replaced. Local shell commands use `cmd.exe` on native Windows and `sh` on Unix. A native Windows release needs verified NTFS locking, durable replacement and recovery, shell behavior, and multi-process tests before it can promise the same semantics. The separate C client library also has Unix-oriented build tooling. [Filesystem](../engine/src/fs.rs) · [System host](../engine/src/host.rs) · [C library build](../capi/build.rs)

## Evaluator stack on small hosts

The CLI reserves 1 GiB of virtual address space for its evaluator stack by default. A kernel can refuse this reservation before the first command runs, even if the working set would fit. If startup reports `cannot start evaluator`, try a smaller reservation in MiB.

```sh
KRUSTDB_EVAL_STACK_MIB=256 krustdb -e '6*7'
```

The setting accepts integers from 64 to 1024. An invalid setting exits with status 2 before opening a database. The recursion guard uses half the selected space, so deep calls can return `'stack` sooner. Exercise your deepest queries and startup scripts before changing a service. Set the variable for each CLI process, including backup and inspection commands. The `-w` heap budget and worker stacks are separate.

## Try a persistent instance

From the repository root on macOS, or on Linux with a recent Rust and C toolchain, build the server and run it in a dedicated state directory. The working directory also anchors relative table paths.

```sh
cargo build --release --locked -p krustdb-engine --bin krustdb
server="$PWD/target/release/krustdb"
mkdir -p "$HOME/krustdb-data"
(cd "$HOME/krustdb-data" && "$server" -L events.log -p 5010)
```

Connect a q IPC client to `127.0.0.1:5010`. Use uppercase `-L` for sync-before-acknowledgment. Lowercase `-l` buffers writes. Starting without a log leaves in-memory assignments volatile. Retain the default file policy for IPC clients. The conformance workflow enables `--remote-files` specifically to test file operations. [CLI](../engine/src/bin/krustdb.rs) · [Durable mode](storage.md#durable-mode)

For a remote host reachable over SSH, keep the server running there and run this on the client machine. The client can then use the same local address.

```sh
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:5010:127.0.0.1:5010 user@db-host
```

The default listener binds to IPv4 loopback. Define a password hook in the startup script to require application credentials, and use mode 2 with certificates for a TLS-only service. For remote clients the SSH tunnel above also preserves local binding. [Native TLS listener](#native-tls-listener)

## AWS, Azure, and Google Cloud

Terraform configurations for [EC2](../deployment/aws/README.md), [Azure VMs](../deployment/azure/README.md) and [Compute Engine](../deployment/gcp/README.md) provision a private VM and attach an independently owned data disk. Each directory includes its inputs, a provider lock file and a credential-free mock plan. Use Terraform 1.7 or later for the mock tests. Each configuration runs the same Ubuntu installer with a release checksum and an ext4 filesystem UUID. The service starts once that filesystem is mounted and listens on loopback. Keep backups on separate storage.

The shared installer ran on an Ubuntu 24.04 ARM64 guest with a dedicated ext4 filesystem. The test rejected a bad checksum and an incorrect mounted volume, preserved the PID on a repeat installation, restored 140 from a separate backup, and recovered 140 after reattachment. Provisioning, cloud-specific attachment timing and native backup restoration on each provider still require a live account.


Each provider can host the same Linux service without a provider-specific engine adapter. Start with a private Linux VM, one writer, and a separately attached persistent data disk formatted with ext4. Mount it at `/var/lib/krustdb`. Set the service to require that mount so a missing disk cannot start a second, empty database on the boot volume. A colocated application can connect over loopback. For operator access, the three providers differ mainly in how the tunnel reaches the VM.

| Provider | Compute and persistent storage | Private access |
| --- | --- | --- |
| AWS | EC2 Linux with a separate EBS gp3 volume. Configure the data volume to survive instance termination. [EBS volume types](https://docs.aws.amazon.com/ebs/latest/userguide/ebs-volume-types.html) | On an SSM-managed instance, use Session Manager port forwarding to the instance's local port 5010. This needs the SSM agent, IAM permissions, and the client plugin. [Session Manager forwarding](https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-sessions-start.html) |
| Azure | Linux Virtual Machine with an attached Managed Disk. Standard SSD is a pilot option. Measure sync-write latency before choosing a production disk tier. [Disk types](https://learn.microsoft.com/en-us/azure/virtual-machines/disks-types) | Use private SSH or Azure Bastion with native-client tunneling. Tunnel to the VM's SSH port, then use SSH local forwarding to reach database loopback. [Bastion tunnels](https://learn.microsoft.com/en-us/azure/cli/azure/network/bastion#az-network-bastion-tunnel) |
| GCP | Compute Engine with a separate Balanced Persistent Disk or Hyperdisk Balanced, according to machine-series support. [Persistent Disk](https://docs.cloud.google.com/compute/docs/disks/persistent-disks) · [Hyperdisk Balanced](https://docs.cloud.google.com/compute/docs/disks/hd-types/hyperdisk-balanced) | Use SSH through Identity-Aware Proxy and forward a local port over that SSH connection. The VM can have only an internal IP. [SSH through IAP](https://docs.cloud.google.com/compute/docs/connect/ssh-using-iap) |

All three are feasible self-managed deployments. None was provisioned during this investigation. Choose the provider already used by the application, then measure on its actual disk tier. Compare VM hours, persistent capacity and provisioned performance, snapshots, transfer charges, and any paid bastion. For a small intermittently used instance, disks, backups, and access infrastructure can continue to cost money while compute is stopped.

## Recovery and release criteria

1. **Back up the full instance.** For the first release, stop the writer and any external table writers, snapshot or copy every data volume, and preserve startup scripts, configuration, and required keys separately. The embedded `backup_log` API backs up log history. Splayed tables and partitioned databases can live outside that history. Keep an independent backup and restore it onto a fresh host. Verify both a logged value and representative on-disk tables before allowing writes. Set the backup interval from the acceptable data-loss window and measure the time to restore. [Backup implementation](../engine/src/eval/log.rs) · [Historical databases](storage.md#historical-databases)
2. **Measure on the smallest supported device.** Named active logs replay incrementally. Checkpoint sealing and journal backup verification stream the log. A single large record, a serialized checkpoint image, a backup-point ledger or legacy log migration can still require memory proportional to its size. Splayed updates can temporarily retain multiple table generations. The evaluator requests a 1 GiB *virtual* stack, which is distinct from resident RAM. Measure peak memory, temporary disk usage, restart time, and latency at realistic sizes before publishing a Pi minimum or picking a cloud VM size. [CLI stack](../engine/src/bin/krustdb.rs) · [Log processing](../engine/src/eval/log.rs) · [Table publication](../engine/src/eval/publish.rs)
3. **Package and qualify once per platform.** Publish versioned, checksummed Linux x86-64, Linux ARM64, and macOS ARM64 binaries, a Linux service unit and a macOS launchd definition. Test each artifact on a clean host through IPC write, forced restart, second-writer refusal, disk-full recovery, and backup restore. Repeat boot and volume-restore tests on each cloud. Verify an upgrade and restore with the previous binary and its matching backup. The regression with a nonempty read-only metadata directory passed as an unprivileged user on macOS, including a subsequent append. Repeat it with the service account and filesystem used for deployment. [Qualification report](roadmap/QUALIFICATION.md)
4. **Define failover explicitly.** A persistent disk makes replacing a VM possible. Automatic cross-zone failover and engine replication are separate capabilities. For a single-writer pilot, stop or fence the old writer before starting a replacement. Use object storage for independent backups and a mounted block filesystem for live data.

### Back up and reopen a logged database

On the running database console, enter `\backup /path/to/backup` to capture acknowledged log history while the writer owns the log. The command also works with `system "backup /path/to/backup"` subject to the session’s file-access policy. For a stopped database, use the following commands. The first opens the existing log under its writer lock and performs normal startup recovery before copying it. The second opens the backup in a fresh process.

```sh
krustdb --backup-log /data/store.log /backups/today
krustdb -L /backups/today/store.log -e 'count trade'
```

Refreshing the same directory checks the existing backup’s lineage. Back up HDB directories, startup scripts and keys separately.

## Native TLS listener

Set `KX_SSL_CERT_FILE` to the server's PEM certificate chain and `KX_SSL_KEY_FILE` to the matching PEM private key. Launch `krustdb -L store.log -E 2 -p 5010` for TLS-only IPC. Mode 1 also accepts plain IPC on that port. For mutual TLS, set `KX_SSL_VERIFY_CLIENT=YES` and supply client trust anchors in `KX_SSL_CA_CERT_FILE`. Start clients with their server trust roots and the hostname on the server certificate.

TLS terminates in the server process. IPC and web handlers share the negotiated stream directly and receive the original peer address. The reader and writer have independent deadlines. Clients use `hopen (":tcps://db.example:5010";5000)` with a CA certificate in `KX_SSL_CA_CERT_FILE`. The client checks the server hostname. To use mutual TLS, supply a client certificate and key in `KX_SSL_CERT_FILE` and `KX_SSL_KEY_FILE`. Replace the certificate, private key and optional client CA files at their configured paths to rotate them. The listener checks the file contents once per second. New connections use the replacement after it validates. An incomplete or mismatched pair leaves the previous identity active. Existing connections keep their negotiated session.

## Installing a native package

Run `deployment/packaging/build.sh` to build a tarball and SHA-256 checksum for the host, or download the matching artifact from the manually triggered **Native packages** workflow. Verify the checksum inside its directory with `shasum -a 256 -c *.sha256`. Extract the tarball and install `krustdb/bin/krustdb` at `/usr/local/bin/krustdb`.

On Linux, including Raspberry Pi OS 64-bit, a systemd-enabled WSL2 distribution, or a Linux VM, install the included `krustdb.service` in `/etc/systemd/system`, run `sudo systemctl daemon-reload` and `sudo systemctl enable --now krustdb`. The service creates a private state directory in `/var/lib/krustdb` and listens on loopback port 5010. On cloud VMs mount persistent block storage at that path before starting the service. When using a dedicated mount, add `ConditionPathIsMountPoint=/var/lib/krustdb` to the unit's Unit section to prevent writing to the root filesystem if the volume is absent. Reach the private listener with `ssh -L 5010:127.0.0.1:5010 vm`.

Build the image with `docker build -t krustdb .`. To publish the database on the host's loopback interface on Linux, Docker Desktop or WSL2, use the following command. The service listens on the container interface and retains its state on a named volume.

```sh
docker run -d --name krustdb -p 127.0.0.1:5010:5010 -v krustdb-data:/data --restart unless-stopped krustdb --listen 0.0.0.0 -L store.log -p 5010
```

For a private VM service, supply the assigned private address with `--listen IP`. Use the TLS and authentication settings above when serving remote clients. The default CLI and systemd service bind to loopback.

### macOS user service

After installing the macOS binary, run the packaged `macos-agent.sh` as the account that will own the data. It writes a per-user LaunchAgent and creates a private working directory under `~/Library/Application Support/KrustDB`. The service binds to loopback port 5010 and opens the durable log in that directory. To use a different installation or data directory, pass the absolute binary path and absolute state directory as the first two arguments.

```sh
./krustdb/macos-agent.sh /usr/local/bin/krustdb
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.marginalzero.krustdb.plist"
launchctl print "gui/$(id -u)/com.marginalzero.krustdb"
```

The agent runs for the logged-in user. Stop it with `launchctl bootout "gui/$(id -u)/com.marginalzero.krustdb"`. Output and errors go to `service.log` and `service.err` in the data directory.

### Password files

Start a TLS listener with `krustdb -U /etc/krustdb/users -E 2 -p 5000` to require credentials from a local file. Each line contains a username, a colon and its password. The loader accepts plaintext and the legacy q MD5 and SHA-1 hex formats. It rejects duplicate usernames and malformed lines. Restrict access to the file to the service account.

After replacing the file, run `\u` on an authenticated administrative connection or at the console. New logins use the replacement after a successful reload. Existing IPC sessions continue. If parsing fails, the previous credentials stay active. When a startup script also installs a `.z.pw` hook, both checks must accept the request. The file applies to IPC, HTTP and WebSocket admission. [KX password-file options](https://code.kx.com/q/basics/cmdline/#-u-usr-pwd)

Inside a TLS request, `.z.e` reports the negotiated protocol and cipher. When the peer supplied a certificate, `.z.e[`CERT]` includes its subject, issuer, serial, validity dates and verification result. A local or plaintext request returns an empty dictionary. [KX connection status](https://code.kx.com/q/ref/dotz/#ze-tls-connection-status)

### Native Windows preview

Run `python deployment/packaging/windows.py` from a checkout with the Rust MSVC toolchain and Visual Studio C++ build tools. The command creates a Windows ZIP and a SHA-256 manifest under `dist`. The Windows package workflow checks file locking, publication, shell commands and restoration before uploading the ZIP. On a clean desktop, verify the downloaded ZIP against its manifest with `Get-FileHash`, extract it, and start PowerShell in a writable directory for database state. If you extracted the package here, this example creates a log, makes an offline backup, then opens the restored database.

```powershell
.\krustdb\bin\krustdb.exe -L store.log -e 'counter:40+2'
.\krustdb\bin\krustdb.exe --backup-log store.log restored
.\krustdb\bin\krustdb.exe -L restored\store.log -e counter
```

The expected result on the last line is `42`. The x64 GNU/LLVM build was cross-compiled and its PE imports inspected. Native NTFS durability and the MSVC CI run still need qualification.

### Small Linux device recovery check

On a systemd host with cgroup v2, util-linux and e2fsprogs, run the following from the source checkout. The command needs root to create a private mount namespace and a disposable 48 MiB ext4 image. It accepts a packaged executable, runs it under a 512 MiB memory limit with swap disabled and a one-CPU quota, and verifies rollback after an actual full-filesystem write, restart, and backup restore after unmounting the source. It prints the architecture and peak cgroup memory. Run it on the target board to qualify that board's OS and kernel. The package workflow exercises it on Linux x86-64 and ARM64 when dispatched.

```sh
sudo sh deployment/packaging/linux-device-check.sh /usr/local/bin/krustdb
```

### Encrypted file exchange and key rotation

The storage probe uses disposable files and the repository's public test keys. It reads a compressed, encrypted vector across a block boundary, opens an encrypted splayed table with nested cells, refuses missing or incorrect keys, rotates a copy to a second key, and reopens both generations in fresh processes.

```sh
python3 engine/tests/encrypted_storage.py --subject target/release/krustdb
python3 engine/tests/encrypted_storage.py --subject target/release/krustdb --reference /path/to/licensed/q
```

With a licensed q executable, both engines take turns writing, reading, and rotating the files. A single-engine pass verifies the KrustDB restart and key-rotation path.

## IPC queue memory

Configure process-wide queue credits before starting the server. These independent environment variables take unsigned decimal byte counts, read once on first use. The defaults are 1 GiB for incoming requests (`KRUSTDB_IPC_INPUT_BYTES`), 256 MiB for incoming replies (`KRUSTDB_IPC_REPLY_BYTES`) and 1 GiB for queued sends (`KRUSTDB_IPC_OUTPUT_BYTES`). Invalid numeric settings warn and use the default. Size these pools for the target device and largest accepted messages, particularly if raising `--max-ipc-frame`.

Input credits cover the declared frame, any expanded frame and estimates for decoded collections including nested list slots. Allow headroom above wire length even for one large vector. A send holds credit for retained buffer capacity, shared across broadcast recipients. Per-link frame counts and wire byte statistics stay separate. A failed global reservation closes the affected ordinary connection or rejects a broadcast before submission. No evaluator waits for a global credit. These limits cover queued payloads. Allocator overhead, temporary conversions, parser state, web input, interned symbols, OS buffers and application state need additional memory.

## Diagnosing slow subscribers

An explicit flush waits on the evaluator thread for the local writer. A broadcast waits in handle order under one deadline, so a slow reader can delay unrelated queries. The acknowledgement covers local writes. It gives no guarantee that a remote application processed the message.

A Rust host can keep an `Arc<krustdb_engine::ipc::FlushMetrics>` and pass a clone to `db.set_flush_metrics(Some(metrics.clone()))` before serving clients. Read `waits()`, `errors()` and `timeouts()` from the host. The five wait buckets start at 0, 1, 10, 50 and 1,000 milliseconds. Each attempted link contributes one sample, including failures. A timeout counts as an error. Reads of separate counters can overlap a new sample. Collection is off by default.

Compare interval deltas with the pending bytes in `(-38!handle)` followed by the `m` field. Test the expected burst size against the slowest subscriber with the same queue limits and flush policy as production. The counters retain no handle identifiers, messages or client addresses.
