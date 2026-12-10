# Security Policy

`hx` is a per-device background daemon that stores a device token
(`~/.let/hx/config.json`, mode `0600`), mints signed upload URLs, and mirrors
local AI session transcripts to a remote gateway. Because it auto-updates and
handles credentials, we take security reports seriously.

## Supported Versions

`hx` auto-updates to the newest released build (`hx update`). Only the latest
released version is supported; older versions cannot be pinned for security
fixes.

| Version        | Supported          |
| -------------- | ------------------ |
| latest release | :white_check_mark: |
| older releases | :x:                |

## Reporting a Vulnerability

**Please do not open a public GitHub issue for security vulnerabilities.**

Report privately through either channel:

- **Preferred:** GitHub Private Vulnerability Reporting — the "Report a
  vulnerability" button under this repository's **Security** tab
  (<https://github.com/hx-framework/hx/security/advisories/new>).
- **Email:** security@let.ai. If you would like to encrypt your report, ask for
  our current PGP key in your first (unencrypted) message and we will provide
  its fingerprint before you send any sensitive details.

Please include the affected version/commit, impact, and reproduction steps.
Findings against the self-update path, credential storage, or the
transcript-upload pipeline are prioritized.

## Response Targets

| Stage                              | Target                  |
| ---------------------------------- | ----------------------- |
| Acknowledge receipt                | within 2 business days  |
| Initial assessment / triage        | within 7 days           |
| Fix or coordinated-disclosure plan | within 90 days          |

## Scope

In scope: this repository's source and released binaries. Out of scope:
third-party dependencies (report upstream), social engineering, and physical
attacks. The gateway/host lives in `hx-fortress`; the wire protocol in
`hx-protocol`.

### Local web UI (`hx ui`)

`hx ui` serves the HX Client web app from the binary over plain HTTP. On a
normal host it binds `127.0.0.1` only. Inside a container it binds a wildcard
instead (`::`, dual-stack, with an IPv4-only `0.0.0.0` fallback) — the
container's loopback is unreachable from the host browser, so a published port
(`docker run -p`) needs a non-loopback listener to forward into, on either IP
family. The bind address is **not** the access boundary. The Host allowlist rejects
browser DNS-rebinding and any raw-container-IP request (403); a non-browser peer
on the same bridge can forge `Host: localhost` and reach the socket, but the
per-run bearer token — 256-bit, never sent to a peer — gates every data and
action endpoint, so such a peer gets only the data-free static shell and a
version string. Nothing crosses the container boundary unless the operator
publishes the port (an explicit gesture); note `docker run --network host`
shares the host netns, so the wildcard is then a real LAN bind (still token-gated).
Loopback is a browser-trusted origin, so no certificate is involved. The API is
gated by a per-run bearer token: the launch URL carries a key in the URL fragment
(never sent on the wire), the page exchanges it for a session token held in
`sessionStorage` and sent via a custom header — deliberately not a cookie,
since localhost cookies are shared across every port. The launch token is
reusable within a short TTL (not single-use — link previews, prefetch, and
multi-tab commonly fetch the link more than once); the TTL bounds how long a
token captured from the browser-opener argv on a shared multi-user host stays
valid, and the owner key that gates the instance-reuse handshake lives only in
the 0600 server-info file, never in a URL or argv. All requests
pass a Host allowlist (DNS-rebinding gate) and non-GET requests an Origin
check; responses carry a CSP whose `script-src` lists exact inline-script
hashes. The server reads daemon state and settings; it never serializes the
device token into any response, and `state.json` stays daemon-owned (mutating
maintenance actions stop the daemon first, exactly like the CLI). Findings
against this surface are in scope.

### The laptop's key for code

`hx` signs its requests for a git password with a P-256 key whose private half
never leaves the laptop's chip (`src/laptop_key.rs`). `hx doctor laptop-key`
makes or opens it, signs a test message and checks the signature.

On a Mac the key is made inside the Secure Enclave by CryptoKit
(`src/laptop_key_macos.rs` and `.swift`). hx keeps only the key's
`dataRepresentation`, in `~/.let/hx/laptop-key/secure-enclave` (mode 0600):
the private key encrypted by the Secure Enclave with a key that never leaves
it, which no other machine can use. No keychain item is involved, so the plain
command-line build needs no entitlement, and a new version of hx opens the same
key. The key signs with no prompt once the Mac has been unlocked after a
restart, and never leaves the Mac. What it proves is the laptop, not the
person: any program running as the same user can ask the Secure Enclave to sign
with it, as it could ask hx, but no one can copy it off the Mac. A Mac without a
Secure Enclave (an Intel Mac without Apple's T2 chip) gets no key.
`hx uninstall --purge` deletes the file, and with it the key.

On Windows the key is made inside the TPM 2.0 chip by Windows' Microsoft
Platform Crypto Provider (`src/laptop_key_windows.rs`): a persisted
`ECDSA_P256` key named `hx key for code`, in the user's own key store. Windows
keeps it in the user's profile, encrypted by the TPM, so a copy of the file
opens nothing on another machine. Its export policy forbids export, it has no
PIN and no UI policy, and every call to it is silent, so it signs with no
prompt or fails with a reason. A laptop with no TPM 2.0 chip gets no key. What
the key proves is the laptop, not the person at it: any program that runs as
that Windows user can ask it to sign.

On Linux the key is made inside the laptop's TPM 2.0 chip
(`src/laptop_key_linux.rs`), which hx reaches through the kernel's resource
manager, `/dev/tpmrm0`, speaking the few TPM 2.0 commands it needs itself
rather than linking the TPM2 Software Stack. The chip makes the key under the
storage key it derives from its owner hierarchy's seed, and hands back the
private half only wrapped by that storage key; hx keeps the wrapped key in
`~/.let/hx/laptop-key/tpm2` (mode 0600). No other chip can load it, nor this
one once it is cleared, and hx refuses a key file whose attributes do not say
the chip made the key and keeps it (`fixedTPM`, `fixedParent`,
`sensitiveDataOrigin`). The key has no password and is exempt from the chip's
dictionary-attack lockout, so it signs with no prompt. What it proves is the
laptop, not the person: any program running as the same user, with access to
`/dev/tpmrm0`, can have the chip sign with it, but no one can copy it off the
laptop. `/dev/tpmrm0` is usually open to the `tss` group; a laptop without a
TPM 2.0 chip, or a person outside that group, gets no key and a reason that
names the fix. `hx uninstall --purge` deletes the file, and with it the key.

Findings against this surface are in scope.

### The laptop checks

`hx` sends a few facts about the laptop with its key for code and with each
request for a git password (`src/laptop_facts.rs`): the computer's name, the
operating system with its version and build, on Windows its edition, on Linux
the distribution and its release, and whether the system disk is encrypted. The server decides from them
whether the laptop may hold a customer's code. `hx doctor laptop-facts --json`
prints exactly what is sent; without `--json` it also says how the disk was
read.

Every read is local and needs no administrator rights: on a Mac, FileVault from
`fdesetup status`; on Windows, BitLocker on the system drive from the BitLocker
library's `FveGetStatusW`, or from the shell's `System.Volume.BitLockerProtection`
when the library cannot answer; on Linux, whether `/` and the home folder sit on
LUKS all the way down to their disks, from `/proc/self/mountinfo` and `/sys`.
When `hx` cannot tell, it sends `"diskEncrypted": null` and never guesses. A
program already running on the laptop as the same user could change these
answers: the checks stop a laptop set up carelessly, not one already taken
over. Findings against this surface are in scope.

### Work Locally (`hx git setup`, `hx git-credential`)

The key that signs requests for git passwords is a P-256 key made inside the
laptop's chip, which signs with it and never hands it out, so a copy of hx's
files opens nothing on another machine. A build people install has no software
key; one exists only in test builds. Each request carries an ECDSA signature
over SHA-256 of its exact body bytes, and a password request also carries the
time and a fresh random nonce, so let.ai can refuse a captured request sent
again later.
A password names one repository, lasts 5 minutes, and is handed to git on
stdout only: hx writes it to no file and no log. What `hx git setup` keeps on
the disk is no secret: the key's id at let.ai, the door's address and the
gateway (`~/.let/hx/git.json`). Values git would read as more than one line are
refused, so a password cannot carry attributes of its own into git.
`hx git setup --remove` has let.ai revoke the key with the device token alone
(the key may already be gone), then deletes it from the chip; when let.ai
cannot be reached, the key is deleted all the same.

### Self-update trust model

`hx` updates itself by fetching a binary and its SHA-256 from the gateway's
download proxy over HTTPS (HTTP is permitted only for the loopback `--local`
dev gateway). The SHA-256 protects integrity in transit but not provenance:
today the trust chain is **the gateway's honesty plus TLS**, with no publisher
signature verified against a key pinned in the client. A compromised or
successfully impersonated gateway could therefore serve attacker bytes with a
matching checksum. Adding a pinned-key publisher signature over releases is
tracked hardening (`src/update.rs`).

## Safe Harbor

We will not pursue legal action against researchers who act in good faith,
avoid privacy violations and service disruption, and give us a reasonable
opportunity to remediate before public disclosure.
