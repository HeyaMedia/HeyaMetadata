-- A work ID connects all editions of a book. An edition ID cannot replace it.
ALTER TABLE wiki_entities ADD COLUMN openlibrary_work text;

-- A film or series can name the people who received a prize or nomination.
CREATE INDEX wiki_award_people ON wiki_facts USING gin (people)
    WHERE type IN ('won','nominated');
