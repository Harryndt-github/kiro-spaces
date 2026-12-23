# Security policy

The current release is a developer preview for use on a trusted workstation. The default branch receives fixes.

## Report privately

Use [GitHub's private vulnerability reporting form](https://github.com/Harryndt-github/kiro-spaces/security/advisories/new) when enabled. If the form is unavailable, contact the maintainer through an existing private channel or open an issue requesting a private contact with no technical details. Never paste a working credential, customer prompt, private repository content or sensitive log in an issue.

Include the version or commit, platform, impact and minimum reproduction using synthetic data. Give the maintainer time to investigate before sharing details publicly.

## Trust boundaries

- Bind to loopback. This is a single-user hub. If you set `server.api_token_env`, ensure the variable is nonempty before starting the server. A missing value leaves API routes without bearer authentication. The token covers `/api` and `/mcp`. It does not cover every web route or proxied app.
- Process agents, MCP servers, app launchers and provider CLIs run with your operating system permissions. Review commands, manifests, arguments and working directories first. Use a disposable workspace with minimal credentials. Shell controls in the harness do not sandbox external agents.
- Inspect CLI tool approval flags before enabling real accounts. The full example includes broad tool access. Start with the isolated demo profile. Do not point it at an untrusted directory.
- Treat model output and tool results as untrusted. Review plans before actions with side effects. Context can move between providers. Use only data you have permission to send to each destination.
- Keep keys in environment variables. Keep local config, task history, service tokens, usage files and backups out of Git. Inspect the local data directory before sharing diagnostics or screenshots.
- Check the entire Git history, CI logs, artifacts, image contents and rights to third-party materials before changing repository visibility. Rotate any exposed credentials and remove affected artifacts before publication.
