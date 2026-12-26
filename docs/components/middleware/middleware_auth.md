# Middleware Authentication Module

## Overview

API keys are checked in two places:

- `crates/prism-core/src/middleware/auth.rs` contains `ApiKeyAuth`, which verifies keys, enforces their limits and counts their usage.
- `crates/server/src/middleware/auth.rs` contains the Axum middleware that reads the credentials of a request: `api_key_middleware` for the RPC server and `admin_auth_middleware` for the admin API.

With `auth.enabled = true`, `main` creates one `ApiKeyAuth` and shares it between both servers. There must be only one per process, because rate limits and quotas are counted in memory.

## RPC Requests

1. `api_key_middleware` takes the key from the `X-API-Key` header, or from the `api_key` query parameter if there is no header.
2. `ApiKeyAuth::authenticate` verifies the key. It must be active, not expired, and have the scope `rpc` or `full`.
3. The middleware adds a `KeySession` (the key and the `ApiKeyAuth`) to the request.
4. The RPC handler calls `KeySession::authorize` for the request, or for each request of a batch. It checks, in this order, the allowed methods, the daily limits and the rate limit.
5. After a request, the handler calls `KeySession::record` for the usage statistics.

Requests that `authorize` rejects do not count towards any limit.

### Responses

| Situation | HTTP status | JSON-RPC error |
|-----------|-------------|----------------|
| Key missing, unknown, revoked or expired | 401 | none |
| Key is only for the admin API | 403 | none |
| Key database not available | 503 | none |
| Method not allowed for the key | 403 | `-32001` |
| Rate limit or daily limit reached | 429 | `-32005` |

In a batch, the last two apply to single requests: the batch is answered with HTTP 200 and contains the errors of the rejected requests.

## Admin API Requests

`admin_auth_middleware` accepts a request with one of these:

- the configured `admin.admin_token` in the `X-Admin-Token` header
- an API key with the scope `admin` or `full` in the `X-API-Key` header, if API keys are enabled

If neither a token nor API keys are configured, the admin API accepts all requests.

| Situation | HTTP status |
|-----------|-------------|
| Token or key missing or wrong | 401 |
| Key without admin scope | 403 |
| Key database not available | 503 |

## Limits

- **Rate limit:** a token bucket per key. `rate_limit_max_tokens` requests can be made at once, and `rate_limit_refill_rate` requests per second are added again.
- **Daily limit:** `daily_request_limit` requests within 24 hours. The next window starts with the first request after the previous one ended.
- **Daily limit per method:** `max_requests_per_day` in the `api_key_methods` table. Neither the CLI nor the admin API sets it.
- **Allowed methods:** a key without entries in `api_key_methods` may use all methods.

Each Prism process counts on its own. If several processes share a database, each of them allows the full rate limit, and a daily limit can be exceeded.

## Caching and Usage

A verified key is kept in memory for 60 seconds, because verification with Argon2 is slow on purpose. Changes made with the admin API apply immediately. Changes made with `prism-cli` reach a running server after up to 60 seconds, also revoking a key.

Usage is written to the database every 10 seconds and at shutdown (`flush_usage`). If Prism is killed, the usage of the last seconds is lost. If the database cannot be written, the usage is kept and written later.

Method names that Prism does not support are counted together as `unsupported`, because clients choose them.

## Related Components

- [Authentication repository](../auth/auth_repository.md): the key database
- [API key](../auth/auth_api_key.md): data model, key generation and hashing
- [Rate limiting](middleware_rate_limiting.md): the token bucket
