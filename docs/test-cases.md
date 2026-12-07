# Crawlboard manual test cases

Use a disposable local test database and sample data. Do not enter real
personal information or API keys. The sharing case verifies a draft only; do
not send an email.

## Latest run — 2026-12-01

All five cases passed against a local Docker build using fictional sample data
and temporary in-memory storage. Login enforcement was checked with a separate
test-only instance. The friend-sharing case initially exposed a mismatch: the
browser sent the selected friend ID as a string, while the Rust endpoint
expects a number. The dashboard now sends a numeric ID, and the sharing case
passed on a fresh browser origin after rebuilding. No email was sent.

| Case | Result |
| --- | --- |
| TC-01 | Passed: dashboard and API return 401 without credentials and 200 with valid test credentials. |
| TC-02 | Passed: manually added sample job appeared in the list and its details opened. |
| TC-03 | Passed: listed employer in the matching region reported sponsorship offered; explicit non-sponsorship wording reported not offered. |
| TC-04 | Passed after the friend-ID fix: recipient, job details, note, and Gmail/email-app draft links were correct; no CV, score, or verdict was included. |
| TC-05 | Passed: applied status persisted after refresh and both follow-up reminders remained attached. |

This is a focused manual test run, not exhaustive validation of every feature.

## v0.7.1 regression coverage

The automated Rust suite covers privacy and reliability behavior using local
data; tests do not send prompts or credentials to real AI services.

| Area | Expected |
| --- | --- |
| Job retention | Shortlisted and brought-back jobs are retained, and manually added jobs are not removed by region filtering. |
| Backups | Export omits secret settings; restore merges missing records without overwriting existing conflicts. |
| Provider privacy | Automatic fallback defaults off and requires explicit opt-in; Gemini usage is estimated locally and respects the configured local cap. |
| Outbound activity | External-call records include service and CV-inclusion metadata without prompt or CV content. |
| Company-board health | Consecutive failures are counted and a successful check resets the count. |
| Request safety | Check/test and manual-scoring routes have explicit rate and request-size limits. |

## v0.6.1 regression coverage

The automated Rust suite covers the following with local data and a loopback
mock provider. It does not send prompts or credentials to real AI services.

| Area | Expected |
| --- | --- |
| Active jobs | Empty and Active status filters exclude expired, skipped, rejected, and other-region jobs; the selected-region filter excludes out-of-region results. |
| Search ordering | Current-run jobs appear first, score-sorted ahead of older results; Any region and a single-region override are honored. |
| History | Expired and 14-day-old eligible jobs remain stored; applied/interview/offer jobs are exempt; Bring back restores a job and retains its saved documents. |
| AI providers | OpenAI-compatible JSON requests and responses are exercised against a local mock server; OpenRouter and NVIDIA keys are encrypted at rest. |
| Job-source links | Third-party aggregator URLs are not used as employer application links; We Work Remotely homepage redirects and pages without the job title are blocked. |
| Deal-breakers | Saving rules persists them and recomputes a fictional job's verdict; the test uses an isolated database. |
| Starter sources | Refresh pauses retired built-in boards, adds nine verified feed sources across the target regions, preserves custom sources and saved jobs, and is repeatable. |
| Job passport | Source/application link checks save their outcome and timestamp; sponsorship that is not mentioned stays Unknown; issue reports are saved locally only. |
| Search counts | Today labels database-wide totals and distinguishes saved matches from saved-but-hidden region/title matches. |

## TC-01 — Dashboard loads and login is enforced

**Preconditions:** Crawlboard is running locally with a test username and
password configured.

**Steps:**
1. Open the dashboard without signing in.
2. Sign in with the configured test credentials.
3. Open the dashboard and refresh the page.

**Expected:** The unauthenticated request is rejected. After signing in, the
dashboard loads and remains usable after refresh.

## TC-02 — Add a job manually and verify its details

**Preconditions:** Signed in to the local test instance.

**Steps:**
1. Add a sample job with a title, employer, location, country, posting URL, and
   description.
2. Open the newly added job from the jobs list.

**Expected:** The job appears in the list with the submitted details, and its
   detail view opens without an error.

## TC-03 — Check sponsorship and designated-employer signals

**Preconditions:** Signed in to the local test instance.

**Steps:**
1. Add a sample job for a test employer on an included designated-employer
   list, using a matching listed region and description stating that visa
   sponsorship is available.
2. Open the job details and inspect its sponsorship and target-list fields.
3. Add another sample job whose description says sponsorship is not provided.

**Expected:** The first job shows the offered signal and a designated-employer
   match. The second job does not incorrectly report sponsorship as offered.
   Treat these as screening hints and verify real job requirements with the
   employer.

## TC-04 — Prepare a job-sharing email draft

**Preconditions:** Signed in to the local test instance, with a fictional
friend in the Friends list and a sample job with a public posting URL.

**Steps:**
1. Open the sample job and choose **Share with a friend**.
2. Select the fictional friend and enter a short note.
3. Review the preview and the generated Gmail and email-app links.

**Expected:** The draft has the selected recipient, job title, employer,
   location, posting link, and note. It does not include a CV, score, verdict,
   or private profile data. Crawlboard does not send the email; do not press
   Send.

## TC-05 — Update a job's application status

**Preconditions:** Signed in to the local test instance with a sample job.

**Steps:**
1. Change the sample job's status to **Applied**.
2. Reopen or refresh the job and inspect its status and follow-up reminders.

**Expected:** The job remains marked as applied after refresh, and the
   follow-up reminders are shown for that job.

## TC-06 — Review a job passport and report a listing issue

**Preconditions:** Signed in to an isolated local test instance with a fictional
job whose source, sponsorship signal, and link-check result are known.

**Steps:**
1. Open the job and review the Trust & eligibility passport.
2. Check the source listing or application link using the available button.
3. Submit a fictional “Wrong or misleading link” report with a short note.
4. Reopen the job details and review the saved check and report.

**Expected:** The passport distinguishes employer-feed information from a
rechecked page, shows “Not stated / unknown” when sponsorship is not mentioned,
and records the latest link-check result and time. The issue report is retained
in the local database only; no external request is made.

## TC-07 — Reconcile search totals with visible Jobs results

**Preconditions:** An isolated local test database with jobs in multiple
regions and statuses.

**Steps:**
1. Run a search that saves an in-region job and out-of-region or close-match
   jobs.
2. Review the Today totals and progress summary.
3. Open Jobs with the default filters, then broaden to Everything + Any region.

**Expected:** Today explains that status tiles are saved-job totals and that
the Jobs count follows its filters. Progress distinguishes newly saved jobs
from saved matches hidden by region/title filters.

## TC-08 — Job-panel actions, validation, reporting, and exports

**Preconditions:** Signed in to an isolated local instance with fictional jobs
and a mock or safe public job-posting URL.

**Steps:**
1. Mark a sample job as **Applied** and confirm the panel closes and the
   Applied filter shows the updated status.
2. Open a job marked **Failed check**, choose **Validate/check job post**, and
   review the result message and updated last-check details.
3. Report a wrong application link, then check the Jobs row and **Log**.
4. Generate the cover letter and tailored CV; download the cover letter text.

**Expected:** Applying closes the panel. Checking makes a request only for the
selected job, leaves its panel open, and displays the result. Reporting closes
the panel, adds an issue badge to the job row, and records the issue type and
note in the local event log. Generated CV and cover-letter controls show green
ready states, and the cover-letter export downloads a text file.
