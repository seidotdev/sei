-- The device from which the user allowed it, if it was one. It ends with the access of that device.
ALTER TABLE plugin_requests ADD COLUMN granted_by_device TEXT REFERENCES paired_devices(id) ON DELETE RESTRICT;
