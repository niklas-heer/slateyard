# Slateyard website

[Fix a departure board with two agents](https://slateyard.nheer.io/#demo). Assign finch and kite in either order. Pick a clock format, compare each branch with the original timetable, then finish the tasks. Both branches stay available for review.

The [simulation](public/demo.js) runs in the browser. The agent names, branch IDs, commits and test results are fictional. Leases advance when you act. Readers can take as long as they need. The demo never starts an agent, opens a socket to the daemon or reads local files. Reload the page or choose **Start over** to reset it.

## Build and test

Run these commands from the repository root with Node.js 24 or later and npm. The build reads the version from Cargo.toml, copies the screenshots from assets and writes static files to website/dist. Check that the release tag exists before publishing the versioned install command.

```sh
mise run site
npm install --prefix website --no-save --package-lock=false playwright@1.63.0 axe-core@4.10.3
website/node_modules/.bin/playwright install chromium webkit
mise run test-site
```

The tests cover the two task orders, both clock formats, keyboard and touch controls, accessibility, layouts and the exact requests the counters send. Local browser tests use the production security policy and serve assets from disk.

To compare the flow with the real CLI, build the local binaries and run the [parity check](parity.mjs). It uses a temporary home, Git repository, daemon and socket. It verifies separate worktrees, a question and reply, result and handoff cards and lease releases. It starts no coding agents and removes the temporary files on exit.

```sh
cargo build --locked --bins
node website/parity.mjs
```

## Daily counts

The page sends an empty POST to its own origin at most once per action per page load. The Worker passes only the action name to a private service. It never sends the chosen time format or branch. Browser automation, local previews, Do Not Track and Global Privacy Control skip counting. The demo works when the service is offline.

| Action | When it counts |
| --- | --- |
| `view` | The page becomes visible |
| `assign` | Someone assigns the first task |
| `answer` | Someone picks a time format |
| `complete` | Both agents release their leases |
| `install` | The build commands copy successfully |
| `docs` | Someone follows the CLI reference or quick start |
| `github` | Someone opens the repository or license |

## Publish

Deploy the private service with a `SlateyardMetrics` entrypoint that accepts all seven actions first. Check the configuration with a placeholder name.

```sh
COUNTER_SERVICE=example-counters node website/deploy.mjs --dry-run
```

Sign in to Wrangler for the account that owns the domain. Set `COUNTER_SERVICE` to the actual service name in the environment. The build writes the binding to the ignored website/.wrangler/production.json file. Publish the slateyard Worker and check the live site without sending counts.

```sh
mise run deploy-site
node website/browser.test.cjs --live
```

To roll back, restore the previous working Worker version in Cloudflare. Keep its hostname and private binding in place.
