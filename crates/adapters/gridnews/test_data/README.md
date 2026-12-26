# GridNews Fixture Sources

The fixtures use the item schemas in the GridNews API v1 documentation, checked on 2026-12-16.
They use fictional headlines, sources, identifiers, symbols, and URLs.

| Fixture                | Source shape                                                                      |
| ---------------------- | --------------------------------------------------------------------------------- |
| `article.json`         | Search response item under `data.articles` in the [Query API reference].          |
| `press_release.json`   | Press release payload with `event: "press_release"` in the [Stream API overview]. |
| `article_minimal.json` | Synthetic article with omitted or null optional metadata.                         |
| `article_invalid.json` | Synthetic article with a numeric ID in place of the required string.              |

The article includes distinct publisher, detection, and catalog times to catch swaps. The press
release uses an estimated ordering time to check that the decoder preserves the estimate and uses
detection time for `ts_event`. The [Query API reference] and [Stream API reference] describe these
fields under `timestamp`.

[Query API reference]: https://www.gridnews.io/docs/query-api/endpoint?ref=nautilus
[Stream API overview]: https://www.gridnews.io/docs/stream-api/overview?ref=nautilus
[Stream API reference]: https://www.gridnews.io/docs/stream-api/endpoint?ref=nautilus
