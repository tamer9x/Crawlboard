# Crawlboard job sources

## Regional source check — 2026-12-05

The nine built-in employer ATS feeds below were queried directly. All returned
HTTP 200 and a valid job list. Location counts are approximate listing counts
from the live feed, not a promise that every role is relevant or remains open.
Listings can change at any time; Crawlboard rechecks a job link before opening
it.

| Company / official feed | ATS | Live jobs | Target-region coverage observed |
| --- | --- | ---: | --- |
| [Airwallex](https://api.ashbyhq.com/posting-api/job-board/airwallex) | Ashby | 519 | 11 Canada, 34 Australia, 2 UAE |
| [Careem](https://boards-api.greenhouse.io/v1/boards/careem/jobs) | Greenhouse | 9 | 5 UAE |
| [Culture Amp](https://boards-api.greenhouse.io/v1/boards/cultureamp/jobs) | Greenhouse | 22 | 7 Australia |
| [Asana](https://boards-api.greenhouse.io/v1/boards/asana/jobs) | Greenhouse | 111 | 25 Canada, 1 Australia |
| [Dropbox](https://boards-api.greenhouse.io/v1/boards/dropbox/jobs) | Greenhouse | 78 | 23 Canada, 2 Australia |
| [GitLab](https://boards-api.greenhouse.io/v1/boards/gitlab/jobs) | Greenhouse | 231 | 45 Canada, 8 Australia, 1 UAE |
| [Lyft](https://boards-api.greenhouse.io/v1/boards/lyft/jobs) | Greenhouse | 147 | 67 Canada |
| [MongoDB](https://boards-api.greenhouse.io/v1/boards/mongodb/jobs) | Greenhouse | 432 | 17 Canada, 13 Australia, 3 Gulf |
| [Stripe](https://boards-api.greenhouse.io/v1/boards/stripe/jobs) | Greenhouse | 750 | 68 Canada, 17 Australia, 3 Gulf |

The verified starter set now has live listings in Canada, Australia, and the
UAE. This is regional presence, not comprehensive coverage of every employer
or country: the Gulf results above are UAE listings, and a broad licensed
Saudi/Qatar/MENA aggregator has not been connected. Adzuna's optional API
currently searches Canada, Australia, the United Kingdom, the United States,
New Zealand, and Singapore; it requires the user's own API credentials.

### Regional examples from the live feeds

- [Careem — Senior Strategy and Care Transformation Manager, Dubai](https://boards.greenhouse.io/careem/jobs/8789147002?gh_jid=8789147002)
- [Airwallex — Manager, Revenue Strategy & Operations, Canada](https://jobs.ashbyhq.com/airwallex/de4dd643-e827-45c8-8573-7ff6caa2f554)
- [Airwallex — Senior Manager, Internal Audit, Abu Dhabi](https://jobs.ashbyhq.com/airwallex/d3b1674a-4987-40c3-9d68-17f3973f38af)
- [Culture Amp — Workplace Technology Manager, Melbourne](https://job-boards.greenhouse.io/cultureamp/jobs/8435675)

The original Canada-focused Greenhouse snapshot below is retained as historical
context; its counts and postings are not a current availability guarantee.

### Current posting examples

- [Asana — Senior Security Technical Program Manager, Vancouver](https://www.asana.com/jobs/apply/8442315?gh_jid=8442315)
- [Asana — Senior Technical Program Manager, Security, Vancouver](https://www.asana.com/jobs/apply/8293752?gh_jid=8293752)
- [Dropbox — Finance Transformation Project Manager, FP&A, Canada remote](https://jobs.dropbox.com/listing/8381093?gh_jid=8381093)
- [Dropbox — Finance Transformation Project Manager, Order to Cash, Canada remote](https://jobs.dropbox.com/listing/8386763?gh_jid=8386763)
- [Dropbox — Senior Program Manager, Talent Acquisition Strategy, Canada remote](https://jobs.dropbox.com/listing/8405840?gh_jid=8405840)
- [GitLab — Professional Services, Program Manager, Canada remote](https://job-boards.greenhouse.io/gitlab/jobs/8957093002)
- [Lyft — Hardware Program Manager, Longueuil](https://app.careerpuck.com/job-board/lyft/job/8948820002?gh_jid=8948820002)
- [Lyft — Regulatory Operations Program Manager, Toronto](https://app.careerpuck.com/job-board/lyft/job/8935229002?gh_jid=8935229002)
- [Lyft — Senior Technical Program Manager, Finance, Toronto](https://app.careerpuck.com/job-board/lyft/job/8952093002?gh_jid=8952093002)
- [Lyft — Staff Technical Program Manager, Toronto](https://app.careerpuck.com/job-board/lyft/job/8938484002?gh_jid=8938484002)
- [MongoDB — Staff Technical Program Manager, Toronto/Ontario/Quebec](https://www.mongodb.com/careers/job/?gh_jid=8399041)
- [Stripe — Program Manager, Brand Studio, Canada](https://stripe.com/jobs/search?gh_jid=8283778)
- [Stripe — Third Party Risk Program Manager, including Toronto](https://stripe.com/jobs/search?gh_jid=8415328)

No matching project/program management postings in Australia or the Gulf
appeared in that original six-feed snapshot. The current starter set adds
regional employer feeds, but a geographic match still does not guarantee a
role will match every user's title, seniority, or eligibility criteria. Other
boards from the previous starter set were not classified as broken; they were
excluded because they were not part of the current regional source selection.
Some may be resumed from **Companies**. Use **Add companies** to include any
other supported board.

## Source strategy and monetization

The primary channel is the employer's own ATS feed: structured listings,
employer identity, location, and a job-specific destination are less prone to
stale aggregator redirects than scraping search-result pages. An optional
Adzuna API integration adds broader discovery in supported countries when the
user supplies API credentials. Remotive and We Work Remotely remain optional
supplemental feeds; aggregator listings are not treated as verified employer
application links.

No commercial reuse, affiliate, or referral rights are assumed just because a
feed is publicly reachable. Before monetizing a source, verify its current
terms and secure any required commercial/API or referral agreement. Preserve
source attribution and timestamps, deduplicate postings, verify job-specific
destinations, and measure link clicks only under the source's approved terms.
This keeps a future paid directory or referral model grounded in permissioned
inventory rather than scraped listings. It does not imply that monetization is
currently implemented.

## Refreshing the starter list

In **Companies**, choose **Refresh starter sources** to pause previous built-in
boards outside the current nine and add these feeds. Paused board records are
retained and can be resumed manually. Custom boards outside the previous
starter set are untouched. Saved jobs and application documents are never
deleted or changed by this refresh.
