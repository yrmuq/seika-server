# Mobile delivery

WebSockets need no additional provider. The client uses a separate installation ID per account and device. PUT /api/v1/push/device replaces a transport for that installation. DELETE /api/v1/push/device?installation_id=UUID unregisters it. A message read during the short delivery delay is skipped, including when another device reads it.

For UnifiedPush, set UNIFIEDPUSH_BASES to comma-separated trusted HTTPS distributor URL prefixes, including the path when possible. The distributor must accept opaque, unauthenticated wake-up messages (e.g. ntfy with UnifiedPush enabled). The Android app checks message or call state with the authenticated server. Legacy ntfy topics still receive text and should be access controlled.

For FCM HTTP v1, enable the messaging API and give the service account permission to send messages. Supply FCM_CONFIG_FILE as the path to its JSON file outside the repository. Add project-specific fields api_key, sender_id, app_id and dev_app_id from the Firebase Android registrations for the stable package and its .dev variant. Only these public fields and project_id are exposed by /meta. Keep the file readable only by the service account running Seika. The default Compose deployment mounts it read-only. Recreate the server container after editing the environment. The obsolete FCM_SERVER_KEY is no longer used.
