# Admin UI

The web interface of Prism's [admin API](../docs/admin-api/configuration.md). It shows how your providers are doing and how much the cache answers, and lets you change providers, alert rules and API keys.

The released binaries and the Docker image contain it. Turn on the admin API, and open http://localhost:3031/ui/:

```toml
[admin]
enabled = true
admin_token = "a long random text"
```

Sign in with the admin token. An API key with the scope `admin` or `full` works too. If Prism has neither a token nor API keys, you don't have to sign in. `ui_enabled = false` turns off the UI and leaves the API on.

If Prism runs on a server, don't open its admin port to the internet. Use an SSH tunnel: `ssh -L 3031:localhost:3031 user@your-server`

## Pages

| Page | What it is for |
|---|---|
| Overview | Which providers are down, how much the cache answers, and how many calls Prism sends to providers |
| Providers | Add, edit, check, turn off and delete providers |
| Cache | What it holds, and clearing it |
| Traffic | Requests, time to answer, methods and errors |
| Alerts | Open alerts, and the rules that cause them |
| Logs | The newest entries, with filters and a download |
| API keys | Create, limit and revoke keys. Needs `[auth]` in Prism |
| Settings | The settings in use |

Charts over time need Prometheus (`prometheus_url` under `[admin]`). Without it, you see totals since Prism started.

Providers in Prism's config file can only be changed there, except for their weight. A weight changed here applies until Prism restarts.

## Build Prism with it

You need Node.js 22. Build the UI before the server, which then contains the files from `ui/dist`:

```sh
cd ui
npm ci
npm run build
cd ..
cargo build --release --bin server
```

Without `ui/dist`, the server is built without the UI.

## Work on it

Start a Prism with the admin API, for example with `cargo make run-server-admin`. Then, in this folder:

```sh
npm install
npm run dev
```

Open http://localhost:5173/ui/. The page reloads on changes, and requests to the API go to `http://127.0.0.1:3031`. For another address:

```sh
PRISM_ADMIN_URL=http://127.0.0.1:4031 npm run dev
```

Before you finish, `npm run lint`, `npm test` and `npm run build` have to pass. Try changes that write something in the browser, with a Prism that is only for testing.

It is written in TypeScript with React, TanStack Query and Tailwind CSS. There is no component, form or chart library. Use the elements of the browser first (`<dialog>`, `<details>`, form validation).

- `src/main.tsx`: routes, and the sign-in in front of them
- `src/pages/`: one file per page
- `src/components/`: shared parts. `page.tsx` has the building blocks of every page, `charts.tsx` all charts, `dialog.tsx` the only dialog
- `src/lib/api.ts`: every request to Prism. `types.ts` has what it sends and accepts
- `src/lib/queries.ts`: `useAction` for everything that changes something, `useHistory` for data over time
- `src/lib/auth.ts`, `session.ts`: sign-in
- Tests are next to what they test, for example `src/lib/format.test.ts`

### What to know about the admin API

Its code is in `crates/server/src/admin`.

- Many errors are plain text instead of JSON.
- The URLs of providers arrive masked. Never send one back, it would replace the real one.
- Providers from the config file have their name as ID. Prism refuses to edit or delete them, only their weight can be changed until a restart.
- The settings cannot be changed at runtime.
- An API key is in the answer to its creation and never again.
- `/admin/apikeys` is 404 if `[auth]` is off.
- `source` in an answer says if it comes from Prometheus. If not, `data` is a single value for the time since the start.
- Without Prometheus, the numbers for each method can miss requests under load. Their sum can be lower than `total-requests`, which does not.
- Counts of a provider start over with every scoring window (30 minutes by default), except for `calls`, which count since the start. The figures on the overview count since the start.
- `p99Improvement` in the hedging statistics is an estimate, not a measurement. Don't show it.
- The server allows the UI to load its own files only (`Content-Security-Policy` in `ui.rs`): no inline scripts, no `data:` URLs, nothing from other servers.

### Design

The tokens in `src/index.css` are those of the [website](https://prismrpc.dev).

- The spectrum means "answered from the cache" and nothing else. What a provider had to be asked for is drawn in ink.
- A state is always a shape, a colour and a word, never only a colour.
- No cards. Headings, lines and space separate things.
- The monospace font is only for what someone could type: URLs, methods, keys, settings.
- Text says what something does, in plain words. A button and the message after it use the same verb.
- Every page has to work at 375 px width and with the keyboard. Wide tables scroll inside `TableScroll`.
