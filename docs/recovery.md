# Restoring a Seika backup

Keep one recovery point for PostgreSQL, encrypted uploads and avatars. A database dump contains file references. The objects themselves are in local storage or the configured object store.

1. Pause writes on every server instance, including file cleanup. Record the server version, schema version, user and message counts, and a sample of file IDs and expected contents. Include both old and recent attachments, private uploads and avatars.
2. Take a consistent logical backup of PostgreSQL and a snapshot of the corresponding storage, preserving object keys. Keep secure access to the matching storage encryption key separately. Verify that both backups completed before resuming writes.
3. Rehearse on an isolated network with a fresh database and a writable copy of the object snapshot. Keep the original data untouched. Block external delivery and production service access, including Redis and push destinations. A restored database may contain pending notifications.
4. Restore the database and use the matching storage key with the copied objects. Start the matching server version first. Compare counts, read a conversation, download the sample files as their intended users and compare the bytes. Check avatars, quotes and call cards. Restart the test instance and repeat.
5. Before a version upgrade, test it on a second disposable copy and verify the same records again. If migration fails, preserve the original recovery point, correct the cause and retry. Never edit the applied migration ledger or point a test server at production storage.
6. Discard disposable copies securely after verification. Repeat the rehearsal after storage or key changes and before major upgrades.
