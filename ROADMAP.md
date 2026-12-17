# Roadmap

What we are building now, what comes next, and what users have suggested. This file is the source for [webclaw.io/roadmap](https://webclaw.io/roadmap). Once something ships, it moves to the [changelog](https://webclaw.io/changelog).

## Suggest something

1. Edit this file on GitHub and add your item at the end of `## Suggested`, in the format below.
2. Open a pull request. A check validates the format.
3. When we merge it, it shows up on [webclaw.io/roadmap](https://webclaw.io/roadmap) within an hour.

One item looks like this:

```
### Short title, at most 80 characters
- area: API
- from: @your-github-handle
One or two sentences on what you need and why, at most 300 characters.
```

`area` is one of `API`, `MCP`, `CLI`, `Monitoring`, `Dashboard`, `Docs`. `from` is your GitHub handle; we use `users` for items many people asked for and `team` for our own.

## Now

### Monthly and one-time credits as two balances
- area: Dashboard
- from: users
See your monthly plan credits and your purchased or bonus credits separately, with the date your monthly credits reset next to them.

### Entity extraction: emails, phones and social links
- area: API
- from: users
Pull contact details and social profiles out of any page as structured fields.

### Debug details on failed scrapes
- area: API
- from: users
Know why a scrape failed and what to try next, straight from the response.

### Partial-page warnings and result feedback
- area: API
- from: team
Get told when a page came back incomplete, and flag results that look wrong.

### Browser actions guide
- area: Docs
- from: users
Every action (click, scroll, wait for selector, run JavaScript) and its fields documented in one place.

## Next

### Country selection for scraping
- area: API
- from: users
Choose the country a page is fetched from (US, UK, Australia and more), so you get local prices, stock and delivery info.

### Async batch with a callback URL
- area: API
- from: users
Send a large batch and get a webhook call when it finishes, for serverless setups that can't hold a connection open.

### Smarter diffs and saved snapshots
- area: Monitoring
- from: users
Store snapshots by name and compare them while ignoring rotating ads and timestamps.

### More watches and a monitoring feed
- area: Monitoring
- from: users
A higher watch limit on bigger plans, and one feed for everything you monitor instead of checking each run.

### More options in the hosted MCP
- area: MCP
- from: users
Main-content and llm format switches on the hosted scrape tool, and large crawls saved to a file instead of filling the chat.

### More social platforms and Google Maps
- area: API
- from: users
Ready-made extraction for more social sites and for Google Maps places.

### Ad library counts
- area: API
- from: users
The number of active ads an advertiser runs, read from public ad libraries.

### Bring your own proxies
- area: API
- from: users
Use your own proxy subscription with the hosted API.

### Optional robots.txt rules for crawls
- area: API
- from: users
A switch that makes crawls follow robots.txt and Crawl-delay.

## Suggested
