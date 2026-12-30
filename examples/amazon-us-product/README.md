# US Amazon product data

Amazon chooses the price, the buy box and the stock it shows from the delivery address, and a visitor with no address gets one guessed from their IP address. A page fetched from outside the US shows that country's currency, or "No featured offers available" when the item does not ship there. To get the US price, set a US ZIP code in the page before reading it.

Since 1.0 there is no Amazon-specific extractor: `POST /v1/scrape/amazon_product` answers `410 Gone`. Use a normal scrape with page actions.

## The steps

[`us-zip.json`](./us-zip.json) opens the "Deliver to" box, enters ZIP 10001 (New York), reloads the page and returns the delivery line, the price and the title as `js_results`. Change `10001` to the ZIP you buy for.

```json
{"deliver": "New York 10001", "price": "$99.00", "title": "Apple AirTag (1st Generation) - 4 Pack. ..."}
```

Without the steps, the same page fetched from Italy said `"deliver": "Italy"` and had no price at all.

## Hosted API

```bash
curl -X POST https://api.webclaw.io/v1/scrape \
  -H "Authorization: Bearer $WEBCLAW_API_KEY" \
  -H "Content-Type: application/json" \
  -d "{\"url\": \"https://www.amazon.com/dp/B0D54JZTHY\", \"formats\": [\"markdown\"], \"actions\": $(cat us-zip.json)}"
```

`js_results` in the response holds the JSON string from the last step, and `markdown` holds the whole page as a US visitor sees it.

## CLI

Page actions need a build with the `browser` feature and a local Chrome.

```bash
webclaw https://www.amazon.com/dp/B0D54JZTHY --actions @us-zip.json -f json
```

## When it comes back empty

If Amazon answers with its "Click the button below to continue shopping" page instead of the product, webclaw reports the page as blocked rather than returning it as content. Retry the URL; with `WEBCLAW_API_KEY` set, the CLI and MCP server hand blocked pages to the hosted API.

The selectors in `us-zip.json` are Amazon's own and can change. If `deliver` stops showing your ZIP, open the page in a browser and check the IDs of the "Deliver to" link and the ZIP input.
