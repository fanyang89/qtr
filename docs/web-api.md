# Web UI and API

qtr serves its Web UI, REST API, OpenAPI reference, and ticketed VNC WebSocket endpoint from one Rust process.

For local development, follow [Getting started](getting-started.md#run-the-development-servers). Frontend implementation notes and routes are documented in [`web/README.md`](../web/README.md).

## Production-Style Server

Build the Web UI and start the authenticated server manually:

```bash
pnpm -C web build
openssl rand -hex 32 > .qtr-api-token
cargo run -- web --api-token-file .qtr-api-token
```

Open <http://127.0.0.1:8080/access> and store the token for the current browser tab. Management endpoints are under `/api/v1`; `/api/v1/health`, `/api/v1/openapi.json`, and `/docs` are public. VNC connections use short-lived, single-use tickets issued by the authenticated API.

## Install Jobs and Server State

Fedora installations are persistent jobs under `/api/v1/install-jobs`. Requests use `mediaId` and `imageId` instead of host paths. The default roots are `.tmp/iso`, `.tmp/disks`, and `.tmp/logs`; server state and VM manifests are stored under `.qtr/server`. Override them with `--media-root`, `--image-root`, `--log-root`, and `--state-dir`.

SQLite uses WAL mode, queued jobs resume after restart, and jobs that were running are marked `interrupted` without deleting uncertain VM resources. Cancelling an interrupted job acknowledges it and releases its resource reservations.

## Server-managed Runs

`/api/v1/runs` provides opt-in persistent ownership for VM definitions, linked
clones and cloud-init seeds. Record intent before creation, retry identical
requests after lost responses, and explicitly recover cleanup after client or
server restart. Cleanup verifies file identity and VM UUIDs; it forcibly stops
owned VMs but never adopts resources by name. See [Server-managed runs](managed-runs.md).

## Guest Readiness and Addresses

Authenticated automation can query `GET /api/v1/vms/{name}/guest-status` without adding Guest Agent latency to the normal VM list or detail endpoints. Each request is a one-shot observation bounded to about two seconds. Existing inactive VMs and running guests without a responsive QEMU Guest Agent still return `200`: inspect `domainState`, `guestAgentReady`, and `networkInterfacesAvailable` instead of treating HTTP success as guest readiness.

When the Guest Agent supports `guest-network-get-interfaces`, the response includes deterministically ordered interfaces and addresses. `usable` is false for malformed, loopback, unspecified, multicast, link-local, IPv4 broadcast, or IPv4-mapped IPv6 addresses. Poll this endpoint with a deadline and backoff until `guestAgentReady`, `networkInterfacesAvailable`, and at least one address suitable for the caller are present; then perform a protocol-specific readiness check such as opening SSH. The endpoint does not wait for SSH or expose Guest Agent errors.

## VM Lifecycle API

Authenticated lifecycle operations use `POST /api/v1/vms/{name}/{action}`. In addition to `start`, `shutdown`, and `destroy`, the API exposes `reboot`, `reset`, `suspend`, and `resume`. `reboot` requests an orderly guest reboot, while `reset` immediately resets the virtual hardware and may cause data loss. Suspending an already paused VM and resuming an already running VM are successful no-ops; other invalid source states return a conflict. Lifecycle mutations are serialized with install and resource changes for the same qtr server.

The REST lifecycle handlers are covered with libvirt's test driver. The real-libvirt E2E harness also starts the authenticated Web server and exercises REST start, suspend, resume, and reset. It uses an empty disk; the separate [cloud guest E2E](cloud-vm-e2e.md) validates Guest Agent readiness, SSH, cloud-init completion, and orderly reboot with a real guest.

## Installation Media

The ISOs page supports authenticated, streaming upload and protected deletion. Uploads are limited to 32 GiB by default; override the limit with `--max-iso-upload-bytes`. Existing ISO IDs are never overwritten.

The inventory reports invalid files, install-job reservations, and every live or persistent VM tray reference. Deletion is blocked while any reference remains.

`POST /api/v1/media/cloud-init` creates a managed NoCloud seed ISO for a cloud image. The JSON request supplies an `.iso` ID, `instanceId`, `localHostname`, `userData`, and optional `networkConfig` and `vendorData`. Decoded fields are limited to 1 MiB each and 2 MiB in total; the route accepts up to 16 MiB of JSON so escaped content within those decoded limits is not rejected prematurely. qtr writes the standard root-level NoCloud files, generates YAML `meta-data`, and builds an ISO9660 filesystem with the `cidata` volume label. Attach the resulting media ID as a VM CD-ROM. Existing media is never overwritten. The host needs `genisoimage`, which the RPM installs as a runtime dependency. Seed builders are serialized and terminated after two minutes.

VMs support multiple CD-ROM trays with stable IDs. The VM detail page can insert, replace, or eject managed ISO media while a VM is running, blocked, paused, or shut off. Adding or removing an entire tray requires the VM to be shut off without a managed save image. Eject keeps the virtual drive and removes only its media; removing a tray never deletes its ISO. qtr does not force eject guest-locked media.

## Managed Disks

The Disks page creates, expands, and deletes managed raw and qcow2 images without host shell access. The API also accepts authenticated, streaming imports at `PUT /api/v1/images/{id}` with `Content-Type: application/octet-stream`; the `.raw` or `.qcow2` suffix selects the required format. Imports are limited to 64 GiB by default (`--max-image-upload-bytes`), validated with `qemu-img`, published atomically, and never overwrite an existing image. Imported images must be standalone and cannot reference an external backing or data file. It reports the detected format, virtual capacity, VM attachments, and automated-install reservations. Deletion is blocked while an image is attached or reserved, and expansion only increases capacity and requires every attached VM to be powered off.

Managed images can be attached to or detached from powered-off VMs on the VM detail page. A writable image can be attached to only one VM, and qtr refuses to detach a VM's last disk. Expanding virtual capacity does not resize guest partitions or filesystems.

`POST /api/v1/images/{id}/clone` selects the clone operation by destination ID. The source must not be attached to a VM or reserved by an install job. Managed runs use the same rules.

- `{"id":"node.raw"}` creates an independent copy-on-write file from a raw source using Linux `FICLONE`. Both files must reside on the same reflink-capable filesystem. There is no backing image or full-copy fallback. A QCOW2 source or unsupported filesystem returns `409 Conflict`.
- `{"id":"node.qcow2"}` creates a linked QCOW2 overlay from a raw or QCOW2 source. The response reports the source as `backingImageId`. A backing image cannot be attached writable, resized, or deleted while a managed overlay depends on it; deleting an overlay leaves its backing image intact.

## Network Security

qtr serves plain HTTP. Keep the default loopback binding or put a TLS reverse proxy in front of qtr on trusted networks. The proxy must support WebSocket upgrades for the VNC console. The server logs a warning when plain HTTP listens on a non-loopback address.

## OpenAPI

The running server exposes Swagger UI at `/docs` and its OpenAPI document at `/api/v1/openapi.json`. The versioned document is committed as [`openapi/qtr-v1.json`](../openapi/qtr-v1.json).

Regenerate it after changing API handlers:

```bash
task openapi:generate
```

## VM Tuning Updates

`PUT /api/v1/vms/{name}` accepts the schema 6 `vcpuTune` and `numaTune` objects documented in [VM Configuration](vm-configuration.md#cpu-and-numa-tuning). Omit either field to preserve its current libvirt XML, or send `null` to remove qtr-managed tuning nodes. The simplified `POST /api/v1/vms` request does not accept tuning; create the VM first and apply tuning with `PUT`.
