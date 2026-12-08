# Connect: `connect`

> **Quome Cloud only.** `quome connect` links this computer to **Quome Cloud** (`api.quome.cloud`) so Claude Code can use it. It is separate from [`quome login`](session.md), which authenticates the CLI against **Quome Enterprise** with an org API key. `login` and every existing command are unchanged and do not use the connection described here.

## `quome connect`

Gives this computer its own agent key, asks you to approve it in the browser, and registers the Quome MCP server (see [`quome mcp`](mcp.md)) with Claude Code.

```
Connect this computer to Quome Cloud

Usage: quome connect [OPTIONS] [API_URL]

Arguments:
  [API_URL]  Quome Cloud API URL (default: the saved profile's API URL when reconnecting, else https://api.quome.cloud)

Options:
      --name <NAME>        Name shown for this agent in the console (default: "Claude Code on <hostname>")
      --profile <PROFILE>  Profile to save the connection under
      --console <CONSOLE>  Console URL (default: the API URL with `api.` replaced by `console.`)
      --issuer <ISSUER>    Issuer URL (default: the API URL with `api.` replaced by `auth.`)
      --no-mcp             Do not register the MCP server or install skills in any agent client
      --client <CLIENT>    Set up only these clients: claude, codex, opencode, antigravity (default: every installed client)
      --scope <SCOPE>      Ask the approval for only these capabilities (repeatable, or comma-separated)
      --org <ORG>          The organization (slug) the approval must be for
      --hybrid-key         Also create a post-quantum (hybrid Ed25519 + ML-DSA-65) key and sign this agent's assertions with it. The sign-in service must accept hybrid agent keys
      --json               Output as JSON
  -h, --help               Print help
```

### What happens

1. **A key is made on this machine.** The CLI generates a fresh signing key. The private half never leaves this computer.
2. **The browser opens for approval.** The CLI prints a `Key fingerprint: SHA256:abcd…wxyz` line and opens the console's connect page. The page shows the same fingerprint; **compare the two before you approve**. If they differ, do not approve.
3. **You approve; the CLI finishes.** The console hands the grant back to a short-lived listener on `127.0.0.1`. The CLI checks the connection works, saves it, and registers the MCP server.

```console
$ quome connect
Key fingerprint: SHA256:q3Zk…Hn8w
Opening https://console.quome.cloud/connect?name=Claude%20Code%20on%20laptop&…
Waiting for you to approve in the browser...
Registered the quome MCP server with Claude Code (profile cloud).
Connected to Quome Cloud as Claude Code on laptop (org acme), expires 2027-02-01
```

If no browser can be opened, the CLI says so; open the printed URL yourself.

### When the console refuses

If the console will not make the link, the command stops waiting at once, prints why, and exits non-zero. Nothing is saved. The reasons are:

| Code | Message |
|------|---------|
| `models_off` | The console refused: Models is not on for this organization. Quome turns it on per organization; ask your Quome contact. |
| `machines_off` | The console refused: serving models from machines is not on for this organization. Quome turns it on per organization; ask your Quome contact. |
| `computers_off` | The console refused: linking computers is not on for this organization. Quome turns it on per organization; ask your Quome contact. |
| `not_admin` | The console refused: only an Owner or Admin of the organization can approve this. Ask one of them to run this command. |
| `not_member` | The console refused: you are not a member of the organization this link names. Ask an Owner or Admin there to invite you, or run the command again with --org set to an organization you belong to. |

With `--org <slug>` the message names the organization (`organization "acme"`). Any other code prints `The console refused this link (<code>)`; nothing else the page sends is printed. The same applies to `quome models connect` and `quome desktop connect`.

The loopback contract: the console page sends a CORS preflight, then `POST http://127.0.0.1:<port>/callback` with `Content-Type: application/json` and the body `{"state":"<state>","refused":"<code>"}`. The listener allows the issuer's origin and the console's origin, and answers with the allow-origin the request's `Origin` header names (anything else gets the issuer's origin). A refusal with the wrong `state` is answered `403` and the wait goes on; with the right one, `200` with `{"state":"<state>"}`, and the command ends.

### A post-quantum key: `--hybrid-key`

Off unless you ask for it. With `--hybrid-key` the CLI also makes a hybrid key: an Ed25519 key and an ML-DSA-65 key (FIPS 204) used together, so the agent's proof of its key holds as long as either algorithm does. The agent's Ed25519 key stays its identity; the hybrid key is what it signs with.

1. **A quick check first.** Before a browser opens, the CLI reads the service's discovery document. If it does not list `QC1-Ed25519-MLDSA65`, the service takes no post-quantum keys at all and the command stops: `This sign-in service does not offer post-quantum keys at all (its discovery does not list QC1-Ed25519-MLDSA65). Run the command again without --hybrid-key to connect with an Ed25519 key only.` If it is listed, that only shows the service knows the algorithm for client keys, not that it registers agent keys; the CLI says so, and step 3 decides.
2. **The page shows two fingerprints.** The CLI prints a second line, `Post-quantum key: SHA256:…`, and adds the hybrid public key to the link (`hx`). The page shows both; compare both.
3. **The approval must name the key.** The page hands back the name the sign-in service registered the hybrid key under. If it is missing or different, the command stops, saves nothing, and leaves any earlier connection as it was. The approval did create a new agent: the message names it by its principal, its delegation and its key fingerprint (never by display name alone, since your working agent very likely has the same name). Revoke that new agent under Agents, keep the one you already had, then run the command again without `--hybrid-key`. The new agent's key was never saved, so it cannot be used meanwhile.
4. **Every token request is signed with the hybrid key.** The actor assertion's header is `{"alg":"QC1-Ed25519-MLDSA65","typ":"JWT","kid":"<hybrid key name>"}`; its claims are the same as without the option. The signature is the Ed25519 signature followed by the ML-DSA-65 one (3,373 bytes); the assertion is about 4.7 KB.

The hybrid key is stored in the same place as the Ed25519 key (the table below), in the same entry. Without `--hybrid-key` nothing changes: the link, the stored entry and every token request are byte for byte what they were. To go back to Ed25519 only, run `quome connect` again without the option. An older CLI reading a profile connected with `--hybrid-key` ignores the hybrid key, signs with Ed25519, and is refused: connect again.

### The agent name

`--name` is what the console lists for this agent. Control and invisible formatting characters are removed, and the name is cut to **64 characters**. The default is `Claude Code on <hostname>`.

### Where state lives

| What | Where |
|------|-------|
| Connection details (agent, org, expiry, URLs) | `~/.quome/cloud.json` |
| The private key, macOS | macOS Keychain, service `cloud.quome.agent`, account = profile name |
| The private key, Linux | `~/.quome/cloud-<profile>.key`, mode `0600` |

`~/.quome/config.json` (the Enterprise login) is not touched. Windows is not supported; `quome connect` exits with code 2 there.

### Claude Code registration

When `claude` is on your `PATH`, `quome connect` runs the equivalent of:

```bash
claude mcp add --scope user quome -- quome mcp --profile cloud
```

An existing user-scope `quome` server is replaced, so reconnecting updates it. If `claude` is not installed, or the command fails, the CLI prints the config to paste into your MCP client instead:

```json
{"mcpServers":{"quome":{"command":"quome","args":["mcp","--profile","cloud"]}}}
```

Pass `--no-mcp` to skip registration entirely.

`--scope <capability>` (repeatable, or comma-separated) asks the approval page for only those capabilities, for example `--scope models_join`. `--org <slug>` names the organization the approval must be for. If the approval lands in another organization, nothing is saved and the command says so. A `models_serve` approval is withdrawn automatically; for any other scope, revoke it under Agents in that organization, then run the command again with the right `--org`.

### macOS Keychain prompt

On macOS the private key is a Keychain item that only the program that created it may read without asking. Release binaries are signed with Quome's Developer ID under the fixed identifier `cloud.quome.cli` and notarized by Apple, so the Keychain treats every release as the same program and a `brew upgrade quome` does not ask again.

You see the dialog ("quome wants to use your confidential information stored in "cloud.quome.agent" in your keychain.") in two cases:

- **Once, on the first signed release**, if your key was saved by an earlier unsigned release. Choose **Always Allow**; later upgrades stay quiet.
- **With a binary you built yourself**, which is not signed with that identity. Each new build asks again.

If you choose Deny, or the dialog goes unseen, the quome MCP server's tools answer "This agent's Quome Cloud key could not be read (Quome Cloud key storage: …)"; restart it (`/mcp` in Claude Code) and answer the dialog, or run `quome cloud status` in a terminal to trigger it there.

To check a binary: `codesign -dvv "$(which quome)"` prints `Identifier=cloud.quome.cli` and an `Authority=Developer ID Application: …` line.

### Profiles and reconnecting

Run `quome connect` again at any time to reconnect, for example after the connection expires or you revoke it. Without an API URL, the command reuses the API URL saved for the profile it connects (`--profile`, or `cloud`) and says so (`Reconnecting to https://api.example.com (profile cloud)`); with no saved profile it connects to `https://api.quome.cloud`. An API URL you give always wins. `quome models connect` and `quome desktop connect` do the same with their own profiles. A running `quome mcp` picks up the new connection on its next call after a disconnected error; you do not need to restart Claude Code (if it still reports the error, restart the MCP server). The new connection replaces the saved one; the old one stays valid until it expires or you revoke it on the console dashboard, and the CLI reminds you of that. `--profile <name>` saves a second connection under another name; without it the new connection becomes the default.

`--json` prints a result object (`connected`, `profile`, `agent_name`, `org_id`, `org_slug`, `expires_at`, `mcp`) on stdout and sends progress lines to stderr.

## Checking and removing the connection

See [Cloud](cloud.md) for `quome cloud status` and `quome cloud disconnect`.
