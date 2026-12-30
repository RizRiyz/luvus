# Security Policy

## Reporting a vulnerability

Please **do not open a public issue** for security problems. Instead, use
GitHub's private reporting: **[Report a vulnerability](https://github.com/RizRiyz/luvus/security/advisories/new)**
(Security tab → *Report a vulnerability*).

You can expect an acknowledgement within a few days. Please include a
reproduction and your assessment of impact if you can.

## Scope & trust model

luvus is a **single-user, local-trust** tool:

- Its control sockets live in `~/.luvus/` (created `0700`, sockets `0600`) and
  grant full control of your panes — protect that directory like your shell.
- Agents and modules you run inside panes execute with your privileges, like
  any terminal. Module *installs* are previewed and confirmed before anything
  runs. Module builds don't inherit Luvus's control variables (`LUVUS_*`).
  That is not isolation: a build runs as you, with the rest of your
  environment, and can reach your sessions like any program you run.
- Git checks that luvus runs on its own (DIFF, FILES, search, the git tab) turn
  off repository settings that name a program. Refusing a bare repository
  committed inside a project needs Git 2.38 or later. Git still trusts the
  `.git/config` of a repository you open, so treat a downloaded project that
  ships its own `.git` folder like any script you run.
- Remote attach rides plain `ssh`. luvus listens on the network only while you
  run `luvus web` or `luvus uhp access`, and only on loopback (`127.0.0.1`).

Reports that cross these boundaries (e.g. another local user reaching the
socket, a repo's data executing code without confirmation, escaping the
module sandbox paths) are exactly what we want to hear about.

## Supported versions

Only the latest release receives security fixes.
