-- Retire only after all installations have upgraded and the baseline includes these changes.
ALTER TABLE push_devices ADD COLUMN installation_id uuid;
ALTER TABLE push_devices ADD CONSTRAINT push_installation UNIQUE (user_id, installation_id);
ALTER TABLE push_devices DROP CONSTRAINT push_devices_transport_check;
ALTER TABLE push_devices ADD CONSTRAINT push_devices_transport_check
    CHECK (transport IN ('websocket','ntfy','firebase','unifiedpush'));
