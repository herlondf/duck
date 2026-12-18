# Security / Segurança

## Reporting a vulnerability / Como relatar

Please report vulnerabilities privately through
[GitHub Security Advisories](https://github.com/herlondf/duck/security/advisories/new),
not in a public issue. Include the Duck version (`duck --version`), the OS and
the steps to reproduce. You will get an answer within a few days; a fix ships
as a signed release and the advisory is published after it.

Relate vulnerabilidades em particular pelo
[GitHub Security Advisories](https://github.com/herlondf/duck/security/advisories/new),
não numa issue pública. Informe a versão (`duck --version`), o sistema e como
reproduzir.

## Threat model / Modelo de ameaça

Duck runs your shells and AI agents. What it protects, and how:

### Other users on the same computer

- The server, each shell host (`ptyhost`), the notifications process and the
  quick-terminal socket check **who connected** before reading or writing
  anything: the same user id on Linux and macOS (or root), the same user SID
  on Windows. Socket and pipe names are not secret (on Linux they show up in
  `/proc/net/unix`), so this check is what keeps other users out. Since 0.7.1.
- The data folder (`~/.local/share/duck`, `%LOCALAPPDATA%\duck`) is private to
  you (`0700` on Unix), and so is the API token (`0600`). The token is new
  every time the server starts.
- The Administrator window on Windows is a separate server with its own pipe
  and data folder (`duck-admin`).

### Programs running inside a pane

- Each pane gets its own token with a limited scope: `api_scope = 'all' |
  'children' | 'read'` in `~/.duck.lua` decides what a pane may do through the
  API (`'children'`: only the panes it created).
- Destructive actions requested by an agent (closing someone else's pane,
  `kill-server`, typing into a pane with an agent) ask first
  (`confirm_agent_actions`). Every API call can be logged (`audit = true`,
  `audit.log`).
- Writing to the clipboard from an app (OSC 52) asks by default
  (`clipboard_write = 'ask'`). Pasting several lines or risky commands
  (`sudo`, `rm -rf`, `curl | sh`) asks first, and control characters are
  removed from what is pasted.
- Titles and notifications coming from apps have control characters removed.

### Secrets on screen

- Tokens that appear on screen (GitHub, OpenAI/Anthropic keys, AWS, JWT, Azure
  PAT, your own patterns) are masked, kept out of recordings and replaced by
  `***` in what agents read through the API.
- `duck guard install` blocks secrets and configured words (client names) in
  commits and pushes.
- Secrets saved with `duck secret` go to the Windows Credential Manager, or to
  `~/.duck/secrets` (`0600`, folder `0700`) on Linux and macOS.

### Other computers (`duck msg`, peers)

- Connections between Ducks use Noise XX (X25519, ChaCha20-Poly1305,
  BLAKE2s). Each computer has a fixed key pair; pairing shows a 9-digit
  confirmation number derived from the handshake, which only matches when
  nobody is in the middle.
- A message from another computer reaches an agent only after you approve it.

### Updates

- Since 0.7.1, every release signs its `SHA256SUMS` with Ed25519
  (`SHA256SUMS.sig`, the `ssh-keygen -Y sign` format). The updater checks the
  signature against the public key built into Duck before trusting any
  package, then checks the package hash. An unsigned release is refused.
- On Linux and macOS the updater no longer runs a downloaded script: it runs
  the `install.sh` inside the verified package.
- `get.sh` and `get.ps1` check the signature with the system's `ssh-keygen`.
  To check by hand:

  ```sh
  echo 'duck-release namespaces="duck-release" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINL22VdjoTwIg519rlJ8hvTnQl0Ur1CcQazM07RtLriq' > allowed
  ssh-keygen -Y verify -f allowed -I duck-release -n duck-release -s SHA256SUMS.sig < SHA256SUMS
  sha256sum -c --ignore-missing SHA256SUMS
  ```

## Out of scope / Fora do escopo

- Someone who already runs code as your user (they can read your files and
  attach a debugger anyway) or as root/Administrator.
- What an agent does with the permissions you gave it: Duck shows and asks,
  but the agent's own permission settings still apply.
- The Windows executables are not code-signed yet, so SmartScreen may warn on
  first run.
