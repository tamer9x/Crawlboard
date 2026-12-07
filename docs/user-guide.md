# Crawlboard v0.7.1 — setup and user guide

A practical guide for setting up Crawlboard and using it to organize a job
search. Crawlboard helps find and review roles, track applications, and prepare
draft application materials. **You review every listing and apply yourself**:
Crawlboard does not submit applications or send email.

## Important: where your information lives

- Crawlboard is local-first. By default, open it on the computer running it at
  <http://localhost:3010>. It does not automatically sync your profile or jobs
  to another computer.
- One database holds one profile and its job-search history. If two people need
  separate CVs and job searches, use separate databases/installs; do not
  overwrite each other's profile.
- Your profile, CV, saved jobs, and application documents are private to this
  local installation. API keys are encrypted on this computer. Keep `.env`,
  `data/`, and `secrets/` private and backed up together. Do not delete them,
  share them, or put them in a shared/cloud-synced folder.

## First-time setup on Windows

1. Install and start [Docker Desktop](https://www.docker.com/products/docker-desktop/).
2. Download and extract the Crawlboard v0.7.1 source ZIP into a permanent local
   folder, for example `C:\Crawlboard`. Avoid extracting it inside OneDrive or
   another synced folder.
3. In the Crawlboard folder, create your private environment file:

   ```powershell
   Copy-Item .env.example .env
   notepad .env
   ```

4. In `.env`, set a private `CRAWLBOARD_USER` and `CRAWLBOARD_PASSWORD`.
   Leave API-key fields empty if you plan to add keys in the dashboard. Do not
   share `.env` or paste its contents into messages.
5. In PowerShell, from that same folder, build and start Crawlboard:

   ```powershell
   docker compose up -d --build
   ```

   The first build needs internet access to download Rust packages. If it says
   it cannot resolve `index.crates.io`, fix the computer/Docker internet or DNS
   connection and retry; it is a network issue, not a reason to delete your
   data.
6. Open <http://localhost:3010> and sign in with the username and password you
   set in `.env`.

To start an already-built installation later, start Docker Desktop and run
`docker compose up -d` in the same Crawlboard folder.

## Set up the applicant's profile

1. Open **Profile** and enter the applicant's name, contact details, work
   authorization, languages, and other relevant information.
2. Paste the CV text and add desired job titles (one per line), titles to
   exclude, and preferred places. Save the profile.
3. Review the **Deal-breakers** below the profile. Set sponsorship, right-to-work,
   office-days, language, and clearance preferences carefully. The Green/Amber/
   Red result is a screening aid, not a hiring decision; check important
   requirements yourself.

## Configure AI (optional, recommended for matching and application drafts)

1. Open **Settings** and add a Gemini API key. Create one through
   [Google AI Studio](https://aistudio.google.com/apikey). You can add optional
   OpenRouter or NVIDIA keys as fallbacks.
2. Press **Save settings**, then use **Test AI fallback** or the relevant
   provider test. Automatic OpenRouter/NVIDIA fallback is off until you
   explicitly enable it.
3. Read the privacy notice shown for each provider. When AI handles a search
   or document request, relevant CV and job details are sent to that provider.
   If you opt into automatic fallback, a provider may receive a prompt before
   failing, so the next provider may receive the same information. Settings
   records which service was contacted and whether CV text was included, but
   does not record prompt or CV content.
4. Gemini usage is shown as an approximate local input-token estimate, not
   Google's authoritative quota. You can set an optional local monthly cap.

API keys are encrypted when stored, but they are still credentials: never share
them. Free-tier access, model availability, and usage limits are controlled by
each provider.

## Find and review jobs

1. Open **Companies** to see the employer career-board feeds. You can add
   supported Greenhouse, Lever, or Ashby board URLs. **Test all boards** checks
   feed availability; a “busy, retry later” result is temporary and does not
   prove the board is broken. A working feed does not guarantee a job is still
   open.
2. On **Today**, select up to two search regions, then press **Find jobs now**.
   You can leave the page while the search runs. Results are saved as they are
   found.
3. Open **Jobs** to search and filter the results. The default **Active jobs**
   view hides expired, skipped, rejected, and other-region jobs. Use the region
   menu to show the regions selected on Today, **Any region**, or one region.
   **Seen this search** marks listings encountered in the latest run; it does
   not mean a listing is new to your database. The Today totals cover all saved
   jobs, while the Jobs count follows the selected filters. Other status choices
   include Applied, Interview, Offer, Rejected, and Skipped.
4. Open a job to review its description, match score, “Can I apply?” checks,
   sponsorship signals, and link warnings. Treat these as helpful checks, not
   guarantees. Confirm the role is still open and that the application page is
   the employer's real, job-specific page before sharing personal information.
   The job's **Trust & eligibility passport** summarizes its source, dates,
   location, sponsorship evidence, and most recent link check. Third-party
   source listings and employer application links are rechecked before they are
   opened; employer-feed job pages open directly. Use **Check job post** to
   validate one job posting without starting another search; the result appears
   in the passport and in a message.
   A successful check means the page responded and its text matched the job
   title, not that every employer claim is guaranteed.
5. If a listing is expired, misleading, or has incorrect details, use **Report
   a listing issue**. The report is saved only in this local Crawlboard
   database and appears in the **Log**; it is not sent to the employer or
   Crawlboard. The job panel closes after saving the report.

## Prepare an application

1. In a job's details, use **Cover letter**, **Tailored CV**, **Interview prep**,
   or **Copy panel** to prepare drafts. Check all AI-generated content for
   accuracy; never submit claims you cannot support. Generated cover letters
   and tailored CVs show a green ready state. Use **Download .txt** or
   **Print / save PDF** under a generated cover letter to export it for upload.
2. Use **Check and open application page** when available, then follow the
   employer's instructions. If no verified application link is available, open
   the posting and find the employer's application page yourself.
3. Complete and submit the application on the employer's website. Return to
   Crawlboard and mark **I applied**; the job panel closes after the status is
   saved. Crawlboard does not apply on your behalf.
4. Follow-up reminders are shown for applied jobs. The Gmail/email options open
   a draft for you to review; you press **Send** yourself.

## History, manual jobs, and sharing

- **History** contains expired jobs and eligible jobs found more than 14 days
  ago. Applied, Interview, and Offer jobs are kept in Jobs. History does not
  delete records; choose **Bring back** to return a job to the normal workflow.
- Use **Add a job** to paste a job description or add details manually,
  especially for a posting that requires you to sign in. Crawlboard does not
  scrape restricted sites such as LinkedIn or Glassdoor.
- The **Friends** page stores contacts on this computer and can prepare an email
  draft for a job. It shares only the job title, employer, location, posting
  link, and your note—not the CV, score, or verdict. Crawlboard never sends it.
- The Today progress summary distinguishes records saved from matches hidden
  by region/title filters. Its status tiles are database-wide totals, not just
  results from the latest search.

## Scheduled searches and backups

- On **Today**, enable **Daily automatic search** and choose a time if desired.
  It runs only while the computer and Docker are on.
- In **Settings**, download a Crawlboard data backup or restore one. Backups
  omit API keys and automatic-fallback consent. Restore merges missing records
  and preserves records already on this computer.
- To back up, stop Crawlboard with `docker compose down` (do **not** add `-v`),
  then make a private copy of `.env`, `data/`, and `secrets/`. The `secrets/`
  folder is needed to unlock saved API keys. Restart with
  `docker compose up -d`.
- **Settings** also checks whether the data folder is writable and warns when
  it detects a OneDrive path. Docker users should check the host's configured
  mount path too. The confirmed **Wipe local data** action removes local
  profile, jobs, documents, keys, settings, and activity history while leaving
  the database and secret-key file in place.
- To update an existing installation, keep its `.env`, `data/`, and `secrets/`
  unchanged, copy in the new application files, and run
  `docker compose up -d --build` from the same folder. Never use
  `docker compose down -v`; it can remove Docker volumes.

## Quick troubleshooting

| What you see | What to do |
| --- | --- |
| Build cannot resolve `index.crates.io` | Check internet/VPN/DNS, restart Docker Desktop if needed, then retry the build. Do not delete the database. |
| A company board says “busy, retry later” | Wait a few minutes and test again. It was not confirmed as broken. |
| No jobs appear | Check the profile, target titles, places, selected Today regions, company feed status, and Jobs filters. Try **Any region** or **Everything** to broaden the view. |
| Profile or jobs appear missing after an update | Stop and check that Docker is running from the original Crawlboard folder with the original `.env`, `data/`, and `secrets/`. Do not reset or initialize a new database. |
| AI features fail | Check the provider key, provider limits, internet connection, and the provider test in Settings. |
