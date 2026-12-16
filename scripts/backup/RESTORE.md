# TakeOff backup

## Restore on a new PC

1. Unzip this anywhere.
2. Double-click **RESTORE.bat**.
3. Approve the Windows install prompts, and do the three sign-ins when asked:
   GitHub (browser), Cloudflare (browser), and SSL.com (username, password and
   TOTP secret from your password manager).

That's it. The repos land on your Desktop as `AppLauncher` and
`tonic-tech-site`. Then `cd` into `AppLauncher` and run `npm run tauri dev`.

Running it again is safe: it skips anything already done.
Or open Claude Code in this folder and say "run RESTORE.bat".

## What's inside

| Folder | Contents |
|---|---|
| `repos/` | Both git repos, full history, every branch (even unpushed ones) |
| `repo-extras/` | Files git doesn't track: icon sources, notes, uncommitted images |
| `secrets/` | **Tauri updater signing key.** Irreplaceable: without it no installed copy accepts another update. Anyone holding it can sign updates. |
| `app-data/` | Your own TakeOff groups and settings |
| `claude-memory/` | Claude Code's notes for each repo |
| `manifest.json` | Which branch each repo was on, and its GitHub address |

## What's NOT inside (lives online, nothing to back up)

- SSL.com signing login: the saved copy only works on the PC that made it. Keep it in a password manager.
- Cloudflare Worker, analytics database and its secrets.
- Lemon Squeezy, GitHub releases, Microsoft Ads.

## Making a fresh backup

From the AppLauncher folder:

    powershell -ExecutionPolicy Bypass -File scripts\backup\backup.ps1

Uncommitted edits to tracked files are not included; the script warns you.
