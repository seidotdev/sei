-- Whether it was written down, beside this database, which program may open the Space. Without that
-- file nobody guesses then.
ALTER TABLE space_state ADD COLUMN program_chosen INTEGER NOT NULL DEFAULT 0 CHECK (program_chosen IN (0, 1));
