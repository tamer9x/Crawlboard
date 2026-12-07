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

```powershell
Copy-Item .env.example .env
docker compose up -d --build
```

Open `http://localhost:3010`. Docker binds to `127.0.0.1` by default. Keep it local unless you deliberately configure a secure remote deployment and set both `CRAWLBOARD_USER` and `CRAWLBOARD_PASSWORD`.

## Data and privacy

- API keys (Gemini, OpenRouter, NVIDIA, Adzuna) are encrypted (AES-256-GCM) before they are saved. The lock key lives in the `secrets/` folder (or in `CRAWLBOARD_SECRET`), kept apart from `data/`. Never commit `.env`, `data/` or `secrets/`, and keep all three out of OneDrive and other synced folders.
- AI prompts contain relevant CV and job details. Gemini is used by default; OpenRouter and NVIDIA automatic fallback is off until explicitly enabled in Settings. When enabled, a failed provider may already have received the prompt before it fails, and the same prompt may be sent to the next provider. Each service may process or retain prompts under its own terms.
- Settings records outbound service, task, time, outcome, and whether CV text was included; it never stores prompt or CV content. The local Gemini usage estimate counts approximate input tokens only and is not Google's account quota; the optional monthly cap is a local safety limit.
- Downloadable backups omit API keys and automatic-fallback consent. Restore merges missing records and keeps existing conflicts. Settings also checks the data folder's writeability and warns when the detected path is in OneDrive; Docker users should also inspect the host mount path.
- The Settings data-wipe action removes local profile/CV, jobs, generated documents, contacts, company sources, keys, settings, and activity history. It leaves the database and secret-key file in place.
- Provider keys are sent only to their configured service in an authorization header, and never written to logs.
- Crawlboard never fetches LinkedIn, Glassdoor, Naukri/Naukrigulf, Indeed-style or social-media pages (their terms forbid automated access). Open them yourself and paste the text into "Add job".
- If `data/flexiops.db` exists and `data/crawlboard.db` does not, Crawlboard continues using the existing database and adds missing columns without deleting its records.

## Security

- Login with constant-time password check and lockout after repeated failures.
- Requests for unknown host names or from other websites are refused (blocks DNS rebinding and cross-site requests).
- Per-route rate limits, a 1 MB general request limit with smaller check/test caps and a 20 MB restore cap, capped page and API reads, SSRF-safe link fetching.
- Container runs as a non-root user, read-only, all Linux capabilities dropped.

## Version history

### v0.7.1 "Privacy & Reliability"
- Add downloadable backups that exclude API keys and automatic-provider-fallback consent; restore merges missing records and preserves existing conflicts.
- Add Settings checks for the data path and writeability, OneDrive warnings, and a confirmed local-data wipe that preserves the database and secret-key file.
- Record contacted external services, task, outcome, and whether CV text was included without storing prompts or CV content.
- Require explicit opt-in before automatic OpenRouter/NVIDIA fallback can send CV-containing prompts. Show Gemini input-token usage as a local estimate, with an optional local monthly cap—not Google's authoritative quota.
- Keep shortlisted, applied, interview, offer, and brought-back jobs from silent expiry; manually added jobs are not hidden by region filters.
- AI-score manually added jobs when a CV and provider are configured, and flag company boards after three consecutive failed checks.
- Add request-size limits and rate limits for check/test and manual-scoring endpoints.

### v0.6.1 "Job History & AI Providers"
- Jobs now honor the Active filter, selected Today regions, explicit region choices, and newest-search-first ordering.
- Today distinguishes all-database totals from the current search and shows saved matches separately from hidden region/title matches.
- Expired jobs and aged unshortlisted jobs move to a non-destructive History page; shortlisted, applied, interview, and offer jobs are kept active, and brought-back jobs are protected from silent expiry.
- Bring back archived jobs without losing their documents or application history.
- Each job has a Trust & eligibility passport with source, location, dates, sponsorship evidence, and the last checked link result. Users can save listing issue reports locally; reports are not sent externally.
- Third-party source listings and employer application links are rechecked before opening, with the result and time recorded for that job; employer-feed job pages open directly.
- Job details use compact, expandable sections; status actions close the panel, and users can recheck one job post, report an issue to the local event log, and export a generated cover letter as text or PDF.
- Generated cover-letter and tailored-CV actions show a green ready state.
- Add encrypted OpenRouter and NVIDIA keys as fallbacks after Gemini, with provider-specific privacy notices and provider connectivity checks.
- Automatic OpenRouter/NVIDIA fallback now requires explicit opt-in; pasted/manual jobs receive AI scoring when a CV and provider are configured.
- Add a local Gemini input-token estimate and configurable monthly safety cap, outbound-service/CV-disclosure history, data-folder health checks, key-free mergeable backups, and a confirmed local-data wipe.
- Track repeated company-board failures and show sources that fail three consecutive checks.
- Third-party feed links are no longer presented as employer application links; source listings are checked before opening, and stale We Work Remotely redirects are blocked.
- “Employer feed” means a job was read from the employer's job system; Crawlboard separately checks the application destination before opening it.
- Refresh the starter job sources to nine tested employer boards spanning Canada, Australia, and the Gulf; previous built-in sources outside that set are paused, never deleted. See the [live source check](docs/job-sources.md).
- Source strategy favors employer ATS feeds and explicitly configured job APIs, not scraped job-board pages. Public feed access alone does not grant commercial reuse or referral rights; review source terms and obtain partner approval before monetizing listings or application clicks.

### v0.5.1 "Clear Messages"
- Adding a friend whose email is already saved now says so clearly instead of "Database operation failed".
- Jobs marked Rejected or No response leave the main list (still under their own filter).
- Marking a job Rejected or Skipped asks for confirmation first.
- New "Stop search" button while a search is running; the progress card says "Search stopped by you" and keeps the jobs found so far.
- If saving your regions fails, the Today page now says "NOT saved" instead of silently keeping the old ones.
- Includes everything from v0.5.0.

### v0.5.0 "Hardened Core"
- Fixed a crash when reading some job pages.
- Gemini: automatic retry and fallback to other models, a "Check all models" button, short clear error messages, honest "AI stopped" status in the progress card.
- Security: constant-time login and lockout, Host/Origin checks, encrypted API keys with a separate `secrets/` folder, capped page reads, rate limits.
- Libraries upgraded (SQLite, sha2); `chrono` removed; `cargo audit` reports no known issues.
- Paste-only rule for LinkedIn, Glassdoor, Naukri and social sites.
- Title matching now needs at least one real key word (not just "Manager" or "Senior").
- Orange buttons, light-green model chips, colour-coded progress steps.
- "Run every day at" now uses your local time zone.
- Renamed from flexiOps to Crawlboard throughout.

## Testing

`cargo test` runs the Rust unit tests; `cargo fmt --check` checks formatting. See [the test cases](docs/test-cases.md) and [starter source check](docs/job-sources.md).
