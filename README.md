# Crawlboard

Crawlboard is a private, local-first job-search assistant for people looking for work and the agents who support their search. Keep a searchable shortlist, discover roles from company career pages and selected job feeds, and organize applications around your skills, preferred titles, locations, and work authorization.

The dashboard helps you review job listings, identify possible sponsorship or safety concerns, score matches, track application stages and reminders, prepare application documents, and share job drafts. You stay in control: Crawlboard does not apply for jobs or send email. Review every listing and AI-generated document yourself.

The backend is written in Rust, the existing JavaScript dashboard is retained, and SQLite stores your local profile and job-search data. The dashboard assets are embedded in the server executable.

## Screenshots

The current dashboard preview uses fictional sample listings and contains no personal profile or API key.

![Crawlboard dashboard with sample listings](docs/screenshots/dashboard-preview.png)

![Crawlboard public GitHub repository page](docs/screenshots/github-repository.png)

The following owner-provided screenshots show an earlier dashboard iteration and are included unchanged; that version used the previous flexiOps name.

![Earlier dashboard showing idle search results](docs/screenshots/dashboard-idle.png)

![Earlier dashboard showing search in progress](docs/screenshots/dashboard-searching.png)

## Run locally

Requirements: Rust 1.85 or newer. Copy `.env.example` to `.env`, then set your own login and any optional API keys. `.env` is ignored by Git.

```powershell
Copy-Item .env.example .env
cargo run --release
```

Open `http://localhost:3010`. The release executable is created at `target/release/crawlboard` (or `target/release/crawlboard.exe` on Windows). Your profile, settings, jobs, and event log are stored under `data/`.

## Run with Docker

```powers
Copy-Item .env.example .env
docker compose up -d --build
```

Open `http://localhost:3010`. Docker binds to `127.0.0.1` by default. Keep it local unless you deliberately configure a secure remote deployment and set both `CRAWLBOARD_USER` and `CRAWLBOARD_PASSWORD`.

## Testing

Run the Rust unit tests with `cargo test` and check formatting with
`cargo fmt --check`. The five documented manual cases cover login, adding jobs,
sponsorship signals, preparing a friend-sharing draft, and application
follow-ups. See [the test cases and latest run results](docs/test-cases.md).
Sharing only prepares a draft; Crawlboard does not send email.

## Data and privacy

- API keys and profile data are kept in the local SQLite database or provided through environment variables; never commit `.env` or your `data/` directory.
- If `data/flexiops.db` exists and `data/crawlboard.db` does not, Crawlboard continues using the existing database and adds missing columns without deleting its records.
- `cargo test` runs the Rust unit tests; `cargo fmt --check` checks formatting; `cargo build --release` builds the standalone server executable.
