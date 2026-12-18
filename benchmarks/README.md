# Quixel Megascans benchmarks

A live Fab search took a median **314.25 ms** in 2.1.0 compared with **281.05 ms** in 2.0.1. The improvement is in reopening a recent public query. A second process returned the cached page in **1.23 ms**.

## First search in a new process

| Query | 2.0.1 live (ms) | 2.1.0 live (ms) | 2.1.0 reopened (ms) | Live responses equal across versions |
| --- | ---: | ---: | ---: | :---: |
| sandstone cliffs | 276.47 | 274.95 | 1.12 | Yes |
| granite rock | 294.66 | 393.49 | 1.45 | No |
| forest roots | 273.19 | 353.03 | 1.37 | Yes |
| cliff rock | 553.34 | 314.25 | 1.16 | Yes |
| red boulder | 281.05 | 286.75 | 1.23 | Yes |
| **Median** | **281.05** | **314.25** | **1.23** | |

[Download the five sets of observations](first-search.json). For each query, the test requested six glTF results with anonymous access. Each cell used a new server. The old version ran either before or after the new pair, alternating by query. Timing began after MCP initialization and covered the first tool call and parsing its JSON result.

The live 2.1.0 call used `refresh=true`. A new process then repeated the same query within the original 60-second cache window. **All five cached responses matched their fresh results exactly.** The JSON field `same_results` compares the two live versions. The live responses for granite rock differed. The run did not record which fields differed. Signed-in searches never use this disk cache.

## Tool calls through Codex

[Codex timing data](codex.json) show a separate run through the local Codex app server. One session per version ran a six-result glTF search for sandstone cliffs, Rock Sandstone details and preview, a local project lookup and a low-quality glTF request. The 2.1.0 search started with `refresh=true`. Every download request hit a previously verified local file, so that row excludes asset transfer time. Each operation ran 11 times in sequence. “First” is the first call of that operation in the session. “Repeat” is the median of its next ten calls.

| Tool (ms) | 2.0.1 first | 2.0.1 repeat | 2.1.0 first | 2.1.0 repeat |
| --- | ---: | ---: | ---: | ---: |
| Search | 319.84 | 0.73 | 377.43 | 0.75 |
| Details | 121.89 | 0.60 | 129.44 | 0.72 |
| Preview | 66.94 | 1.21 | 61.97 | 1.44 |
| Local listing | 1.17 | 0.64 | 1.55 | 0.80 |
| Existing file | 281.06 | 1.91 | 422.61 | 1.81 |

The direct test and the Codex run have different timing boundaries. Neither measures model response time or the Cursor or Claude interface. These are small samples from one Windows x64 setup. Network conditions, account settings, cache state and server load can change the results.

## Earlier Python and Rust builds

[Historical measurements](history.json) include all three consecutive calls per operation through Codex and a separate thread startup measurement. The table shows the median of the three calls in milliseconds. The original client rounded to whole milliseconds. Download requests reused an existing file. Caching and implementation changed across builds, so these timings cannot isolate language overhead.

| Operation (ms) | Python baseline | Python optimized | Rust |
| --- | ---: | ---: | ---: |
| Search | 288 | 2 | 1 |
| Details | 152 | 3 | 1 |
| Preview | 433 | 2 | 1 |
| Local listing | 3 | 3 | 2 |
| Existing file | 468 | 4 | 2 |

[Earlier native stdio timings](direct-native.json) bypassed Codex and used the same server for the sequence. Each operation has one first call, followed by the median and 95th percentile of 20 repeats in milliseconds. The percentile is the 19th of the 20 sorted times. The download row again measured a cache hit.
