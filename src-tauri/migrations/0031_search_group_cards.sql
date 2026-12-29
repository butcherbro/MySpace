-- 0031_search_group_cards.sql
-- Adds Canvas Group titles (`group_cards.title`, ADR-0013) to the FTS5 `search_index`.

CREATE TRIGGER search_group_ai AFTER INSERT ON group_cards BEGIN
    INSERT OR IGNORE INTO search_index_keys (entity_key) VALUES ('c:' || NEW.card_id);
    DELETE FROM search_index WHERE rowid = (SELECT id FROM search_index_keys WHERE entity_key = 'c:' || NEW.card_id);
    INSERT INTO search_index (rowid, entity_id, kind, board_id, title, body)
    SELECT k.id, NEW.card_id, 'group', (SELECT board_id FROM cards WHERE id = NEW.card_id), NEW.title, ''
    FROM search_index_keys k WHERE k.entity_key = 'c:' || NEW.card_id;
END;

CREATE TRIGGER search_group_au AFTER UPDATE OF title ON group_cards BEGIN
    UPDATE search_index SET title = NEW.title
    WHERE rowid = (SELECT id FROM search_index_keys WHERE entity_key = 'c:' || NEW.card_id);
END;

CREATE TRIGGER search_group_ad AFTER DELETE ON group_cards BEGIN
    DELETE FROM search_index WHERE rowid = (SELECT id FROM search_index_keys WHERE entity_key = 'c:' || OLD.card_id);
    DELETE FROM search_index_keys WHERE entity_key = 'c:' || OLD.card_id;
END;

-- Backfill existing group_cards (trashed rows stay indexed; LIVE_FILTER filters at query time).
INSERT OR IGNORE INTO search_index_keys (entity_key)
SELECT 'c:' || card_id FROM group_cards;

DELETE FROM search_index
WHERE rowid IN (
    SELECT k.id FROM search_index_keys k
    JOIN group_cards g ON k.entity_key = 'c:' || g.card_id
);

INSERT INTO search_index (rowid, entity_id, kind, board_id, title, body)
SELECT k.id, g.card_id, 'group', c.board_id, g.title, ''
FROM group_cards g
JOIN search_index_keys k ON k.entity_key = 'c:' || g.card_id
LEFT JOIN cards c ON c.id = g.card_id;
