-- M12: partial change resolution.
--
-- Each edit inside a change now carries its own resolution, so a reviewer
-- can accept some edits of a multi-edit change and reject others. The
-- change itself gains a fifth status for the mixed outcome.

ALTER TABLE edit ADD COLUMN resolution text NOT NULL DEFAULT 'pending'
    CHECK (resolution IN ('pending', 'applied', 'rejected'));

ALTER TABLE "change" DROP CONSTRAINT change_status_check;
ALTER TABLE "change" ADD CONSTRAINT change_status_check CHECK (status IN
    ('awaitingReviewer', 'applied', 'rejected', 'conflicted', 'partiallyApplied'));
