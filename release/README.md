# hx release checks

What `.github/workflows/release.yml` uses to check a build before anyone can install it.

| File | What it does |
| --- | --- |
| `install.sh`, `install.ps1` | let.ai's installers for hx, byte for byte as let.ai serves them at `/install.sh?channel=build` and `/install.ps1?channel=build`, for a let.ai at `http://127.0.0.1:47913`. |
| `serve.py` | Stands in for let.ai while the installers run: serves the two scripts, and the release files the way let.ai's download proxy serves a published hx build (allowlist, content types, the 404 when nothing is published). |
| `check-install.sh` | macOS and Linux: `curl … \| sh`, then checks the binary, `hx --version`, `config.json`, the PATH line and what was downloaded; installs again over it; runs `hx uninstall`; checks that nothing of hx is left. First, with nothing published, the installer must say so and install nothing. |
| `check-install.ps1` | The same on Windows with `irm … \| iex`, in Windows PowerShell 5.1 and in PowerShell 7, plus both binaries' subsystems, the user PATH, the Apps & features entry and the ACL hx puts on `~/.let/hx`. |
| `check-binaries.py` | Linux binaries need glibc 2.17 at most; Windows programs import no Visual C++ runtime DLL; the `-svc` builds are windowless. |

## Rendering the installers again

The two scripts come from `renderHxInstaller` in let.ai's `packages/hx-install-script`, rendered with
the gateway `http://127.0.0.1:47913/_api/hx-gateway` and `channel: "build"`. Render them again the same
way whenever that package changes, so the checks run the installers people actually get.
