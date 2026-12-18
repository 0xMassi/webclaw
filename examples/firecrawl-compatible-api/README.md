# Migrating from Firecrawl

webclaw's unified `/v1` API accepts Firecrawl-style camelCase request options directly on `/v1/scrape` and `/v1/crawl`, so you only need one clean endpoint surface.

## Scrape

```bash
curl -X POST https://api.webclaw.io/v1/scrape \
  -H "Authorization: Bearer $WEBCLAW_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "url": "https://example.com",
    "formats": ["markdown"],
    "onlyMainContent": true
  }'
```

## Crawl

```bash
curl -X POST https://api.webclaw.io/v1/crawl \
  -H "Authorization: Bearer $WEBCLAW_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "url": "https://docs.example.com",
    "limit": 25,
    "maxDepth": 2
  }'
```

Poll or cancel the returned crawl id:

```bash
curl https://api.webclaw.io/v1/crawl/$CRAWL_ID \
  -H "Authorization: Bearer $WEBCLAW_API_KEY"

curl -X DELETE https://api.webclaw.io/v1/crawl/$CRAWL_ID \
  -H "Authorization: Bearer $WEBCLAW_API_KEY"
```

## Map

```bash
curl -X POST https://api.webclaw.io/v1/map \
  -H "Authorization: Bearer $WEBCLAW_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "url": "https://docs.example.com"
  }'
```

## Search

```bash
curl -X POST https://api.webclaw.io/v1/search \
  -H "Authorization: Bearer $WEBCLAW_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "query": "site:docs.rs tokio tutorial",
    "num_results": 5
  }'
```
