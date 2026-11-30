import type { CompanyRef } from "./ats.js";

/**
 * Starter list of companies that publish jobs on Greenhouse, Lever or Ashby.
 * Board names were not live-tested when this build was made: on the first scan Crawlboard
 * checks every board and marks the ones that do not exist, so wrong names are harmless.
 * Add your own target companies by pasting their careers link in the Companies tab.
 */
export const SEED_COMPANIES: CompanyRef[] = [
  { name: "Stripe", ats: "greenhouse", token: "stripe" },
  { name: "Cloudflare", ats: "greenhouse", token: "cloudflare" },
  { name: "Datadog", ats: "greenhouse", token: "datadog" },
  { name: "HubSpot", ats: "greenhouse", token: "hubspot" },
  { name: "Okta", ats: "greenhouse", token: "okta" },
  { name: "Twilio", ats: "greenhouse", token: "twilio" },
  { name: "GitLab", ats: "greenhouse", token: "gitlab" },
  { name: "MongoDB", ats: "greenhouse", token: "mongodb" },
  { name: "Elastic", ats: "greenhouse", token: "elastic" },
  { name: "Airbnb", ats: "greenhouse", token: "airbnb" },
  { name: "Dropbox", ats: "greenhouse", token: "dropbox" },
  { name: "Asana", ats: "greenhouse", token: "asana" },
  { name: "Coinbase", ats: "greenhouse", token: "coinbase" },
  { name: "Instacart", ats: "greenhouse", token: "instacart" },
  { name: "Lyft", ats: "greenhouse", token: "lyft" },
  { name: "Reddit", ats: "greenhouse", token: "reddit" },
  { name: "Pinterest", ats: "greenhouse", token: "pinterest" },
  { name: "Databricks", ats: "greenhouse", token: "databricks" },
  { name: "Discord", ats: "greenhouse", token: "discord" },
  { name: "Gusto", ats: "greenhouse", token: "gusto" },
  { name: "Spotify", ats: "lever", token: "spotify" },
  { name: "Palantir", ats: "lever", token: "palantir" },
  { name: "Notion", ats: "ashby", token: "notion" },
  { name: "Ramp", ats: "ashby", token: "ramp" },
  { name: "Linear", ats: "ashby", token: "linear" },
  { name: "OpenAI", ats: "ashby", token: "openai" },
];
