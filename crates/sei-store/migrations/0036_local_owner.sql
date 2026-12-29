-- Who of Windows a Space belongs to: the whole security identifier. It is written with the Space
-- itself and never later. On Unix, where a number says who somebody is, it stays empty.
ALTER TABLE space_state ADD COLUMN local_owner TEXT CHECK (local_owner IS NULL OR local_owner GLOB 'S-1-*');
