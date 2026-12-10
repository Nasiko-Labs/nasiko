# Installing the Nasiko CLI

One command, no account and no administrator rights. What the CLI installs, changes and sends, its known
vulnerabilities and its resource use are on the [CLI security page](https://registry.nasiko.com/security/cli).

macOS and Linux:

```console
$ curl -fsSL https://registry.nasiko.com/r/nasiko/install | bash
```

Windows (PowerShell):

```powershell
irm https://registry.nasiko.com/r/nasiko/install-ps1 | iex
```

Then check it: `nasiko --version`.

## Signing in

The published CLI talks to the hosted Nasiko control plane until you connect another one, so the next step is:

```console
$ nasiko auth login
```

It signs you in through the control plane's SSO in your browser (`--password` for a username and password
instead), then offers to connect the coding agents it finds on this machine. `nasiko connect <url>` switches to
your own control plane.

The default is baked in at build time from `NASIKO_CLOUD_URL`; a CLI built from source has none and starts with
`nasiko connect <url>`. Setting `NASIKO_CLOUD_URL` when running the CLI overrides it.

## What the installer does

The CLI is published to the Nasiko registry as one multi-platform artifact, `nasiko/nasiko`, with a build for
macOS (Apple silicon and Intel), Linux (x86-64 and arm64, statically linked) and Windows (x86-64). The installer
([`scripts/install.sh`](../scripts/install.sh), [`scripts/install.ps1`](../scripts/install.ps1)):

1. Detects the operating system and CPU.
2. Fetches the release's OCI image index and picks the build for this platform.
3. Downloads that build and **verifies its SHA-256 against the registry's content-addressed digest** before
   installing anything.
4. **Verifies who built it**, on macOS and Windows, and refuses the download otherwise (there is no switch to skip
   this; releases from before signing began fail it):
   - macOS: signed with Nasiko Inc's Developer ID (team `UV259L8J7K`, hardened runtime) and notarized by Apple,
     checked with `codesign`. Apple's notarization record is looked up online.
   - Windows: a valid Authenticode signature whose signer is Nasiko Inc.
5. Installs it for the current user only:
   - macOS and Linux: `~/.local/bin/nasiko`. It never uses `sudo` and never edits your shell profile. If that
     folder isn't on your `PATH`, or another `nasiko` comes before it, it says so and prints the line to add.
   - Windows: `%LOCALAPPDATA%\Programs\nasiko\nasiko.exe`, added to your *user* `PATH` (open a new terminal).

The macOS/Linux script needs `bash`, `curl`, `sha256sum` or `shasum`, and `jq` or `python3`. If piping a script
into a shell isn't allowed where you are, download it, read it, then run it: it's short.

## macOS installer package

For managed Macs (Jamf, Intune, Kandji and other MDM tools), each release also ships a signed, notarized and
stapled installer package that installs a universal `nasiko` to `/usr/local/bin`:

```console
$ curl -fsSLo nasiko.pkg https://registry.nasiko.com/r/nasiko/cli-pkg
$ pkgutil --check-signature nasiko.pkg     # Developer ID Installer: Nasiko Inc (UV259L8J7K)
$ sudo installer -pkg nasiko.pkg -target /
```

The package's notarization ticket is stapled to it, so it installs without a network connection. Its package
identifier is `com.nasiko.cli`, for MDM inventory and receipts (`pkgutil --pkg-info com.nasiko.cli`).

## Checking a download yourself

```console
$ codesign --verify --strict --verbose=2 ~/.local/bin/nasiko && codesign -dv ~/.local/bin/nasiko   # macOS
$ spctl --assess --type install nasiko.pkg                                                       # macOS package
PS> Get-AuthenticodeSignature "$env:LOCALAPPDATA\Programs\nasiko\nasiko.exe"                      # Windows
```

## Resource use

Each release's memory, CPU and network use on macOS and on Windows is measured on the binary that ships: `nasiko status`,
`nasiko agents status`, one `nasiko chat` turn, and the background import of a small and a large Claude Code
history, then a check that nothing is left running. The figures are published with the release as
`nasiko/cli-resources:<version>` (macOS) and `nasiko/cli-resources-windows:<version>`. To measure a build
yourself (macOS, `python3`, no network needed):

```console
$ scripts/measure-cli.sh "$(command -v nasiko)" > resources.json
```

The method and every field are described in [`scripts/measure-cli/measure.py`](../scripts/measure-cli/measure.py).
On Windows the measurement uses the account's real profile folder, so it runs only on a throwaway machine:
[`scripts/measure-cli/on_windows.py`](../scripts/measure-cli/on_windows.py) says how and why.

## Options

| Variable | Default | Purpose |
|---|---|---|
| `NASIKO_VERSION` | `latest` | Install a specific release, e.g. `v0.2.0` |
| `NASIKO_INSTALL_DIR` | `~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\nasiko`) | Where to install |
| `NASIKO_REGISTRY` | `registry.nasiko.com` | Registry to install from (a mirror, say) |

```console
$ curl -fsSL https://registry.nasiko.com/r/nasiko/install | NASIKO_VERSION=v0.2.0 bash
```

## Updating and removing

Run the installer again to update. To remove the CLI, delete the binary (`rm ~/.local/bin/nasiko`, or the
`nasiko` folder under `%LOCALAPPDATA%\Programs` on Windows) and, if you no longer want its settings,
`~/.nasiko/`.

## Building from source

`cargo install --path cli` from a checkout installs the same CLI from source.
