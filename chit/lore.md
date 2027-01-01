# Lore

## Protected Areas

- Ask for explicit approval before adding a SQL migration. Existing databases may already have the earlier migration checksums.

## Required Behavior

- Accept local file buttons only in the sending bot's own direct chat with its owner. Store the URL as data, never open it or allow it as an image.

- Compute last_message_is_mine per viewer from the same visible message as the chat preview. Calls and empty chats never get delivery marks.
- Check optional mobile edit and clear timestamps under the chat lock after resolving existing send receipts. Repeated group requests with one client ID must not create duplicates.
- Reserve optional client UUIDv7 message receipts atomically with the message. Preserve acknowledgements across deletion without exposing cleared content.
- Bind challenges and access tokens to the refresh session. Rotate its token in place, remove push registrations and end sessions on credential resets.
- Preserve standalone private uploads while their owner exists. Queue orphaned private files and avatars when deleting the account. Reclaim unreferenced chat uploads after seven days and schedule deleted chats’ files for retryable removal.
- Serialize timeline writes on the chat before assigning IDs and timestamps. Bound reads and personal clears by committed messages so they cannot swallow an in-flight send.
- Lock referenced files in ID order and recheck references after locking so deleting one post cannot expire an attachment still in use.
- Use the bot, chat and optional client UUIDv7 together for retries. Preserve the acknowledgement after post deletion without duplicating its content.
- Keep the current device in a call until a replacement confirms its connection. Preserve closed anonymous time spans when removing the account so conversation duration remains accurate.
- Only current members’ ballots from their current membership count toward a vote. Recheck majorities after departures and at expiry.
- Use UUIDv7 for new entities and relative object keys for uploads and avatars so storage references survive a change of public host.
- Every server user and the sole `root` administrator must enroll and verify TOTP (RFC 6238); TOTP secrets are domain-independent so 2FA survives domain changes.
- Admin routes and the admin web UI bind only to the isolated `ADMIN_BIND_ADDR` listener by default; public subdomain routing is opt-in through `.env` and Caddy.
- Show admin activity by local calendar day for 7 or 14 days. Use only returned audit entries and disclose the 100-entry limit when reached.
- Keep all six admin sections in the top navigation on wide screens. On narrow screens retain the saved menu width within viewport bounds so the menu and its controls stay reachable.
- Preserve the administrator's language and theme choices across reloads. Only System should follow the browser color scheme. Rose White and Rose Black are independent fixed palettes.
- A single token authorizes inbound bot posts. Rotation revokes the old token. Keep bots with no token inactive until the owner issues one.
- Communist groups forbid direct member/bot edits, renames, and avatar changes: add/remove requires strictly >50% of all current group members, name/avatar votes allow members to submit competing options and pick the plurality winner at expiry, and new non-founder members wait `VOTE_MIN_MEMBERSHIP_HOURS` before initiating votes.
- Owner-mode group creators cannot leave without either transferring ownership to a member active within `OWNER_TRANSFER_ACTIVE_DAYS`, converting the group to communist mode, or deleting the group when they are the sole remaining member.
- Preserve the original storage keys for the stable admin panel. Separate the development panel’s browser preferences and login session, even when both builds use the same origin at different times.
- Copy the complete Ubuntu runtime into a clean final layer to exclude the unused Pebble supervisor from the shipped image. Keep the application working directory at `/app`.
- Keep the package refresh input mounted at the package installation step of both image stages. A stable release can require Ubuntu package updates without a change to the base image digest.
- Connection-aware clients confirm media sessions after LiveKit connects. Count only overlapping participation in conversation duration so ringing and reconnect gaps do not inflate it.
- One call occupies one message at its original start time. Update it in place so later chat messages keep their position and sidebar preview.
- Keep the reply target ID when the original disappears so clients can distinguish a deleted quote from a standalone message.
- A bot owner can delete visible bot posts only in their own direct chat with that bot. Only human authors can edit their own messages. Keep files referenced by any remaining attachment or inline image.
- Schedule notifications with the original write and recheck registration, content, mute and read state at delivery. An idle desktop can stay online while its owner uses another device.
- Preserve bot notification priority and collapse keys when a client recovers recent messages. A missing priority is unknown. A critical post may bypass mute only if the owner allowed it at publication and still allows it at recovery.
- Require an explicit gender choice for new users. Return the value only to the account owner and use grammatical forms for the last-seen status in direct chats.
- Keep manual unread separate from `last_read_at` and filter cleared direct-chat history and quotes per viewer so marking unread or deleting a direct chat never alters the peer's read receipts or history.
- Suppress both message pushes and call ringing/pushes while a chat is muted.
- Allow bot `priority: "critical"` messages to bypass chat mute only when the bot owner explicitly enables `critical_push`; keep `POST /api/v1/webhooks/bot/{id}` accepting both JSON and `multipart/form-data` with required `title`, optional `body`, `chat`, `attachments`, `image_url`, `image_file`, link-only `buttons` (`sign`, `url`), `reply`, `priority`, and `collapse`. Sanitize server-side push previews for both user and bot messages so `[box]...[/hide]` becomes `Hidden`, `[spoiler]` becomes its title or `Spoiler`, `[box]...[/box]` flattens newlines to spaces, and multi-line message bodies preserve line breaks.
- Keep groups and bots private (`is_private = TRUE`) by default; allow joining private groups or opening private bots from a chat share card only after verifying the card was posted in an active non-cleared message in a chat the viewer belongs to. In owner-mode private groups only the owner may share the group; in communist groups any member may share, and privacy changes require a majority vote. Deleting a bot removes all direct chats with that bot.
