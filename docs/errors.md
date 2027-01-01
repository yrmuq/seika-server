# Error Codes

| Code | Meaning / Cause |
|---|---|
| `SEIKA-SRV-1001` | Invalid username, password, or malformed authentication payload. |
| `SEIKA-SRV-1002` | Account is disabled, banned, or temporarily locked due to failed login attempts. |
| `SEIKA-SRV-1003` | Registration is disabled by server policy (`REGISTRATION_MODE=disabled`). |
| `SEIKA-SRV-1004` | Valid one-time invite code is required for registration (`REGISTRATION_MODE=invite`). |
| `SEIKA-SRV-1005` | Username is already registered. |
| `SEIKA-SRV-1006` | Invalid, expired, or revoked access or refresh token. |
| `SEIKA-SRV-1007` | Invalid or expired TOTP verification code. |
| `SEIKA-SRV-1008` | TOTP enrollment or verification is required before accessing protected endpoints. |
| `SEIKA-SRV-1009` | Access denied: `root` administrator privileges required. |
| `SEIKA-SRV-1010` | Rate limit exceeded for this IP address or account. |
| `SEIKA-SRV-1011` | Missing gender at registration or an unsupported gender value. |
| `SEIKA-SRV-2001` | Requested user, chat, message, bot, vote, or file was not found. |
| `SEIKA-SRV-2002` | Forbidden action for current chat membership or governance role. |
| `SEIKA-SRV-2003` | Invalid group governance transition or creator leave attempt without valid successor/conversion. |
| `SEIKA-SRV-2004` | Selected ownership successor has not been active within `OWNER_TRANSFER_ACTIVE_DAYS`. |
| `SEIKA-SRV-2005` | Member has not met `VOTE_MIN_MEMBERSHIP_HOURS` requirement to initiate a group vote. |
| `SEIKA-SRV-2006` | Vote is already closed, duplicate active vote exists, or invalid option submitted. |
| `SEIKA-SRV-2007` | Direct mutation is forbidden in a communist-mode group; initiate a vote instead. |
| `SEIKA-SRV-2008` | Three hours have elapsed since the author sent the message. |
| `SEIKA-SRV-2009` | The other account in this direct chat was deleted. New messages and calls are unavailable. |
| `SEIKA-SRV-2010` | A message changed while it was being edited. Review the current version before saving. |
| `SEIKA-SRV-2011` | The chat was cleared after a message was queued. Restore it to a draft before sending again. |
| `SEIKA-SRV-3001` | Uploaded file or avatar exceeds `MAX_FILE_SIZE_MB` or has an unsupported format. |
| `SEIKA-SRV-3002` | Storage backend read, write, encryption, or deletion failure. |
| `SEIKA-SRV-3003` | Database access failed while selecting or retiring expired storage objects. Cleanup will retry. |
| `SEIKA-SRV-4001` | Invalid or revoked bot webhook token. |
| `SEIKA-SRV-4002` | Bot cannot post in the target chat, including local file buttons outside its owner's direct chat. |
| `SEIKA-SRV-5001` | Call session error or LiveKit token generation failure. |
| `SEIKA-SRV-5004` | Call or connection ended. Close this media session. |
| `SEIKA-SRV-5003` | Repeat ring requested within the ten-second cooldown for that call and recipient. |
| `SEIKA-SRV-6001` | Missing or invalid Firebase project configuration or service key. |
| `SEIKA-SRV-6002` | Push installation lookup failed. |
| `SEIKA-SRV-6003` | Firebase OAuth credential exchange failed. |
| `SEIKA-SRV-6004` | Push delivery failed or returned a non-success status. |
| `SEIKA-SRV-6005` | Unable to reserve pending push deliveries. |
| `SEIKA-SRV-6006` | Unable to record a push result. The reservation will expire and delivery can repeat. |
| `SEIKA-SRV-6007` | A push delivery timed out before the provider confirmed the request. |
| `SEIKA-SRV-9001` | Validation error in request payload or query parameters. |
| `SEIKA-SRV-9002` | Internal database or unexpected server error. |
| `SEIKA-SRV-9003` | Pending requests exceeded the eight-second shutdown grace period. |
| `SEIKA-SRV-9004` | Redis event publication failed. A targeted refresh is queued. |
| `SEIKA-SRV-9005` | Redis subscription unavailable. Reconnection and refresh pending. |
| `SEIKA-SRV-9006` | A required server setting is missing or invalid. |
| `SEIKA-SRV-9007` | The configured storage backend could not initialize. |
| `SEIKA-SRV-9008` | PostgreSQL connection, schema migration or administrator bootstrap failed during startup. |
| `SEIKA-SRV-9009` | The server could not bind the public listener to `PUBLIC_BIND_ADDR`. |
| `SEIKA-SRV-9010` | The server could not bind the admin listener to `ADMIN_BIND_ADDR`. |
| `SEIKA-SRV-9011` | An HTTP listener terminated with an I/O error. |
| `SEIKA-SRV-9012` | The server could not register its Unix termination signal handler. |
| `SEIKA-SRV-9013` | The database cleanup task failed while removing expired records. |
| `SEIKA-ADMIN-1001` | The browser could not reach the admin API. |
| `SEIKA-ADMIN-1002` | The browser could not copy the invite code to the clipboard. |
| `SEIKA-ADMIN-1003` | The browser could not load a language catalog. |

## Deprecated

| Code | Meaning / Cause |
|---|---|
| `SEIKA-SRV-4003` | Outbound webhook target blocked by SSRF protection (retired with outbound webhooks). |
| `SEIKA-SRV-4004` | Outbound webhook delivery failed or returned an invalid response (retired with outbound webhooks). |
| `SEIKA-SRV-5002` | Legacy notification dispatch failure. See the transport and queue errors in the 6000 range. |
