# Crawlboard

Crawlboard is a private, local job-search dashboard for remote, onsite, and visa-sponsoring roles across predefined regions.

It searches company career pages and selected public feeds, applies your profile's title and location preferences, flags possible sponsorship and safety issues, scores matches, and prepares application documents. It never submits an application or sends email.

## Screenshots

The current dashboard preview uses fictional sample listings and contains no personal profile or API key.

![Crawlboard dashboard with sample listings](docs/screenshots/dashboard-preview.png)

![Crawlboard public GitHub repository page](docs/screenshots/github-repository.png)

The following owner-provided screenshots show an earlier dashboard iteration and are included unchanged; that version used the previous flexiOps name.

![Earlier dashboard showing idle search results](docs/screenshots/dashboard-idle.png)

![Earlier dashboard showing search in progress](docs/screenshots/dashboard-searching.png)

## Run locally

Requirements: Node.js 20+.

```powers
npm install
Copy-Item .env.example .env
npm run dev
```

Open `http://localhost:3010`. Set `CRAWLBOARD_USER` and `CRAWLBOARD_PASSWORD` in `.env` to enable login.

## Run with Docker

```powers
Copy-Item .env.example .env
docker compose up -d --build
```

Open `http://localhost:3010`.

## Commands

- `npm test` - run the test suite
- `npm run typecheck` - check TypeScript
- `npm run build` - compile the server
- `npm start` - run the compiled server
Profile, job, and settings data is stored in the local `data` directory.
Profile, job, and settings data is stored in the local `data` directory.
