-- Devices, Workers and the Space are now known by another kind of key. What was paired before keeps
-- its row, and with it all that it approved, allowed and planned. Its old key can equal no new one,
-- so it is let in again only once somebody pairs it in place of itself.
ALTER TABLE hosts RENAME COLUMN noise_public_key TO endpoint_id;
ALTER TABLE paired_devices RENAME COLUMN noise_public_key TO endpoint_id;
UPDATE hosts SET endpoint_id='x25519:'||endpoint_id WHERE endpoint_id IS NOT NULL;
UPDATE paired_devices SET endpoint_id='x25519:'||endpoint_id;
