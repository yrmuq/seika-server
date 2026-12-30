-- Backfill existing accounts only. Future registrations must make an explicit choice.
ALTER TABLE users ADD COLUMN gender TEXT NOT NULL DEFAULT 'male'
    CONSTRAINT users_gender_check CHECK (gender IN ('male', 'female', 'other'));
ALTER TABLE users ALTER COLUMN gender DROP DEFAULT;
