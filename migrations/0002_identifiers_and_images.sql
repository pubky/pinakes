-- 0.3.1: brings a database of 0.2.0 to this version's schema, keeping its data. Every definition that
-- differs is replaced; a function, view, trigger or index not named here is as 0001 made it.
--
-- One transaction (as sqlx runs each file): it applies whole or not at all, and a start after one
-- that was cut off runs it again. It changes definitions and a few rows, and never reads the
-- catalogue cards, so their number does not count: a new constraint is NOT VALID (PostgreSQL holds
-- every new write to it, and never reads the stored rows for it), and no index is built on a table
-- that holds rows. It reads the links and the map cells once each (under 0.1 s in all with 6 million
-- cards and 500,000 cells).
--
-- The locks it needs are free once the daemon before it has stopped. Something else that reads the
-- tables (a `pg_dump`) holds it up: then it gives up here, having changed nothing, and the next
-- start tries again.
SET LOCAL lock_timeout = '30s';


-- ── What search reads ────────────────────────────────────────────────────────────────────────

-- A Wikipedia article is a unit without a start too: one about an event or an event series, typed so
-- by its Wikidata item, has no date of its own.
CREATE OR REPLACE VIEW search_unit AS
    SELECT r.*, r.id AS unit_id, NULL::jsonb AS occurrence
    FROM resource_document r
    WHERE (NOT coalesce(r.type_path @> ARRAY['Event'], false) OR r.start_at IS NOT NULL OR r.doc->>'source' = 'wikipedia')
        AND NOT EXISTS (SELECT 1 FROM resource_alias a WHERE a.alias_id = r.id)
UNION ALL
    SELECT r.id, r.uri, r.host, o.doc->>'type' AS type, ARRAY(SELECT jsonb_array_elements_text(o.doc->'type_path')) AS type_path,
        o.name, NULL::text AS category, o.effective_point AS point, o.start_at, o.end_at, o.venue_id, o.document AS doc,
        o.search_text, r.resolver, r.resolved_at, r.refresh_at, r.status, NULL::text AS osm_type, NULL::bigint AS osm_id,
        md5(jsonb_build_array(r.id, o.uid, o.recurrence_id)::text) AS unit_id,
        jsonb_build_object('uid', o.uid, 'recurrence_id', nullif(o.recurrence_id, ''), 'status', o.status) AS occurrence
    FROM event_occurrence o JOIN resource r ON r.id = o.resource_id
    WHERE r.status <> 'missing';
CREATE OR REPLACE VIEW resource_unit AS
    SELECT r.*, r.id AS unit_id, NULL::jsonb AS occurrence
    FROM resource_document r
    WHERE (NOT coalesce(r.type_path @> ARRAY['Event'], false) OR r.start_at IS NOT NULL OR r.doc->>'source' = 'wikipedia')
        AND NOT EXISTS (SELECT 1 FROM resource_alias a WHERE a.alias_id = r.id);
-- The articles that are units from now on, for the text index.
INSERT INTO search_index_queue(resource_id)
    SELECT id FROM resource WHERE type_path @> ARRAY['Event'] AND start_at IS NULL AND doc->>'source' = 'wikipedia';

-- An update moves the search revision only when a row changes what search reads, its document
-- compared as the text index's queue compares it below: a refresh that changes only when the row was
-- read (`fetched_at`, `ttl_secs`, `resolved_at`, `refresh_at`) or its parser warnings moves nothing.
-- The same for a place (`osm_place`).
DROP TRIGGER resource_revision_update ON resource;
CREATE TRIGGER resource_revision_update AFTER UPDATE OF uri, host, resolver, doc, status, name, type, type_path, category, point, start_at, end_at, venue_id, osm_type, osm_id, osm_version ON resource FOR EACH ROW
    WHEN ((OLD.uri, OLD.host, OLD.resolver, OLD.doc-'fetched_at'-'ttl_secs'-'warnings', OLD.status, OLD.name, OLD.type, OLD.type_path, OLD.category, OLD.point::bytea, OLD.start_at, OLD.end_at, OLD.venue_id, OLD.osm_type, OLD.osm_id, OLD.osm_version)
        IS DISTINCT FROM (NEW.uri, NEW.host, NEW.resolver, NEW.doc-'fetched_at'-'ttl_secs'-'warnings', NEW.status, NEW.name, NEW.type, NEW.type_path, NEW.category, NEW.point::bytea, NEW.start_at, NEW.end_at, NEW.venue_id, NEW.osm_type, NEW.osm_id, NEW.osm_version))
    EXECUTE FUNCTION bump_search_revision();
DROP TRIGGER osm_revision_update ON osm_place;
CREATE TRIGGER osm_revision_update AFTER UPDATE OF doc, status, name, display_name, type, type_path, category, point, bbox, versions ON osm_place FOR EACH ROW
    WHEN ((OLD.doc-'fetched_at'-'ttl_secs'-'warnings', OLD.status, OLD.name, OLD.display_name, OLD.type, OLD.type_path, OLD.category, OLD.point::bytea, OLD.bbox, OLD.versions)
        IS DISTINCT FROM (NEW.doc-'fetched_at'-'ttl_secs'-'warnings', NEW.status, NEW.name, NEW.display_name, NEW.type, NEW.type_path, NEW.category, NEW.point::bytea, NEW.bbox, NEW.versions))
    EXECUTE FUNCTION bump_search_revision();

-- And it queues the row for the text index on the same condition: a refresh that finds the same
-- document (a 304) queues nothing. `point` is compared as bytes: a geometry's `=` does not resolve
-- under the empty search path `pg_restore` sets.
DROP TRIGGER resource_search_index_update ON resource;
CREATE TRIGGER resource_search_index_update AFTER UPDATE OF uri, host, resolver, doc, status, name, type, type_path, category, point, start_at, end_at, venue_id, osm_type, osm_id, osm_version ON resource FOR EACH ROW
    WHEN ((OLD.uri, OLD.host, OLD.resolver, OLD.doc-'fetched_at'-'ttl_secs'-'warnings', OLD.status, OLD.name, OLD.type, OLD.type_path, OLD.category, OLD.point::bytea, OLD.start_at, OLD.end_at, OLD.venue_id, OLD.osm_type, OLD.osm_id, OLD.osm_version)
        IS DISTINCT FROM (NEW.uri, NEW.host, NEW.resolver, NEW.doc-'fetched_at'-'ttl_secs'-'warnings', NEW.status, NEW.name, NEW.type, NEW.type_path, NEW.category, NEW.point::bytea, NEW.start_at, NEW.end_at, NEW.venue_id, NEW.osm_type, NEW.osm_id, NEW.osm_version))
    EXECUTE FUNCTION queue_search_index();
DROP TRIGGER osm_search_index_update ON osm_place;
CREATE TRIGGER osm_search_index_update AFTER UPDATE OF doc, status, name, display_name, type, type_path, category, point, versions ON osm_place FOR EACH ROW
    WHEN ((OLD.doc-'fetched_at'-'ttl_secs'-'warnings', OLD.status, OLD.name, OLD.display_name, OLD.type, OLD.type_path, OLD.category, OLD.point::bytea, OLD.versions)
        IS DISTINCT FROM (NEW.doc-'fetched_at'-'ttl_secs'-'warnings', NEW.status, NEW.name, NEW.display_name, NEW.type, NEW.type_path, NEW.category, NEW.point::bytea, NEW.versions))
    EXECUTE FUNCTION queue_search_index_osm();


-- ── Grouping's marks (no branch for a delete, which no trigger of theirs fires on) ───────────

CREATE OR REPLACE FUNCTION mark_group_dirty() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
 IF TG_TABLE_NAME='resource' THEN
  IF TG_OP='UPDATE' AND (NEW.doc-'fetched_at'-'ttl_secs'-'warnings'-'catalogue'-'labels') IS NOT DISTINCT FROM (OLD.doc-'fetched_at'-'ttl_secs'-'warnings'-'catalogue'-'labels') THEN RETURN NULL; END IF;
  INSERT INTO group_dirty(resource_id) VALUES(NEW.id) ON CONFLICT DO NOTHING;
 ELSE
  PERFORM 1 FROM resource WHERE id=NEW.resource_id FOR NO KEY UPDATE;
  INSERT INTO group_dirty(resource_id) SELECT id FROM resource WHERE id=NEW.resource_id ON CONFLICT DO NOTHING;
 END IF;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION bump_group_child_revision() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
 UPDATE resource SET group_revision=group_revision+1
 WHERE id IN (CASE WHEN TG_OP<>'INSERT' THEN OLD.resource_id END, NEW.resource_id);
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION mark_same_event_dirty() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE target text;
BEGIN
 IF TG_TABLE_NAME='resource' THEN
  IF NOT coalesce(NEW.type_path @> ARRAY['Event'],false)
     AND NOT (TG_OP='UPDATE' AND coalesce(OLD.type_path @> ARRAY['Event'],false)) THEN RETURN NULL; END IF;
  IF TG_OP='UPDATE' AND (NEW.name,NEW.start_at,NEW.point,NEW.venue_id,NEW.type_path) IS NOT DISTINCT FROM (OLD.name,OLD.start_at,OLD.point,OLD.venue_id,OLD.type_path) THEN
   IF NEW.doc-'fetched_at'-'ttl_secs'-'warnings' IS NOT DISTINCT FROM OLD.doc-'fetched_at'-'ttl_secs'-'warnings' THEN RETURN NULL; END IF;
  END IF;
  target:=NEW.id;
 ELSE
  IF TG_OP='UPDATE' AND (NEW.name,NEW.start_at,NEW.point,NEW.venue_id,NEW.status,NEW.url) IS NOT DISTINCT FROM (OLD.name,OLD.start_at,OLD.point,OLD.venue_id,OLD.status,OLD.url) THEN
   IF NEW.doc IS NOT DISTINCT FROM OLD.doc THEN RETURN NULL; END IF;
  END IF;
  target:=NEW.resource_id;
 END IF;
 INSERT INTO same_event_dirty(resource_id) VALUES(target)
  ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=excluded.next_attempt_at WHERE same_event_dirty.next_attempt_at>excluded.next_attempt_at;
 RETURN NULL;
END $$;


-- ── Catalogues ───────────────────────────────────────────────────────────────────────────────

-- GLEIF and Open Food Facts.
CREATE OR REPLACE FUNCTION is_catalogue(name text) RETURNS boolean
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$ SELECT name IN ('wikidata', 'musicbrainz', 'osm', 'openalex', 'podcastindex', 'tranco', 'software', 'gleif', 'openfoodfacts') $$;

-- Whether `type` is a type name as cards store theirs: a bare schema.org (or Pinakes) type name
-- (`Person`, `3DModel`; never `schema:Person`). A test holds every known type to it.
CREATE FUNCTION is_card_type(type text) RETURNS boolean
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$ SELECT type ~ '^[A-Za-z0-9]{1,64}$' $$;

-- Whether a catalogue card's texts and lists are within the caps `Card::checked` holds a card to
-- (`catalogue.rs`, whose constants a test holds equal to these numbers): a type name, a name of 1
-- to 512 bytes, at most 32 other names of 1 to 512 bytes, a description of 1 to 2048 bytes, at
-- most 32 labels of 1 to 20 characters, at most 64 keys of 1 to 512 bytes and at most 32 related
-- links of 1 to 2048 bytes. The table checks each row it inserts or whose capped columns an update
-- names with it (`catalogue_card_caps`: a full import's stamp names none, so it pays nothing), and
-- the importer's write leaves out a row it refuses (`catalogue::store`), so such a row never fails
-- its part. PL/pgSQL, as it costs the least per row (a few microseconds).
CREATE FUNCTION catalogue_card_fits(type text, name text, other_names text[], description text, labels text[], keys text[], related_uris text[]) RETURNS boolean
    LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE
    AS $$ DECLARE x text;
BEGIN
    IF NOT coalesce(is_card_type(type) AND octet_length(name) BETWEEN 1 AND 512 AND coalesce(octet_length(description) BETWEEN 1 AND 2048, true)
        AND cardinality(other_names) <= 32 AND cardinality(labels) <= 32 AND cardinality(keys) <= 64 AND cardinality(related_uris) <= 32, false) THEN
        RETURN false;
    END IF;
    FOREACH x IN ARRAY other_names LOOP IF coalesce(octet_length(x) NOT BETWEEN 1 AND 512, true) THEN RETURN false; END IF; END LOOP;
    FOREACH x IN ARRAY labels LOOP IF coalesce(char_length(x) NOT BETWEEN 1 AND 20, true) THEN RETURN false; END IF; END LOOP;
    FOREACH x IN ARRAY keys LOOP IF coalesce(octet_length(x) NOT BETWEEN 1 AND 512, true) THEN RETURN false; END IF; END LOOP;
    FOREACH x IN ARRAY related_uris LOOP IF coalesce(octet_length(x) NOT BETWEEN 1 AND 2048, true) THEN RETURN false; END IF; END LOOP;
    RETURN true;
END $$;

-- `ids` holds what identifies the item in other databases and its links there, as its source gives
-- them (scheme -> values: `{"P846": ["2435099"], "enwiki": ["Douglas Adams"]}`): data only, read by no
-- join, search or answer. A constant default: the stored rows are not rewritten.
ALTER TABLE catalogue_card
    ADD COLUMN ids jsonb NOT NULL DEFAULT '{}',
    ADD CONSTRAINT catalogue_card_ids_check CHECK (jsonb_typeof(ids) = 'object' AND octet_length(ids::text) <= 65536) NOT VALID;
-- An import of millions of cards leaves the planner without statistics until the table is analyzed,
-- and searches slow with it. The defaults wait for a tenth to a fifth of the table to change, which
-- one catalogue may not reach.
ALTER TABLE catalogue_card SET (autovacuum_analyze_scale_factor = 0.01, autovacuum_vacuum_insert_scale_factor = 0.02);
-- A row over a cap is refused as a check refuses it (`catalogue_card_fits`).
CREATE FUNCTION check_catalogue_card_caps() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    IF NOT catalogue_card_fits(NEW.type, NEW.name, NEW.other_names, NEW.description, NEW.labels, NEW.keys, NEW.related_uris) THEN
        RAISE EXCEPTION 'new row for relation "catalogue_card" violates check constraint "catalogue_card_caps_check"'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'catalogue_card_caps_check', TABLE = 'catalogue_card';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER catalogue_card_caps BEFORE INSERT OR UPDATE OF type, name, other_names, description, labels, keys, related_uris ON catalogue_card FOR EACH ROW EXECUTE FUNCTION check_catalogue_card_caps();

-- Only Wikidata's and OpenStreetMap's cards have a point (`Catalogue::placed`), and a read near a
-- place asks only those two. The other catalogues' `point` indexes held an entry without a point for
-- every card and served nothing.
DROP INDEX catalogue_card_point_musicbrainz_idx;
DROP INDEX catalogue_card_point_openalex_idx;
DROP INDEX catalogue_card_point_podcastindex_idx;
DROP INDEX catalogue_card_point_tranco_idx;
DROP INDEX catalogue_card_point_software_idx;
DROP INDEX catalogue_card_geography_musicbrainz_idx;
DROP INDEX catalogue_card_geography_openalex_idx;
DROP INDEX catalogue_card_geography_podcastindex_idx;
DROP INDEX catalogue_card_geography_tranco_idx;
DROP INDEX catalogue_card_geography_software_idx;

-- The cells' counts follow the cards: a statement's new cards join their cells and its removed
-- cards leave theirs; a cell left with no card is deleted. A card whose point, type or catalogue
-- changes moves when its transaction commits (`move_catalogue_cells`, a deferred row trigger): a
-- full import's stamp (`seen_generation`) names none of these columns, so it fires nothing, copies
-- no row and takes no lock, and a transaction that takes the lock for a move has made all its
-- other writes (its marks for the catalogue join among them), so it never waits for another
-- importer while holding it (each statement's own triggers mark before they take it; nothing sets
-- the trigger immediate). The counts add up in any order (within a transaction a cell may hold a
-- negative count), and a cell is deleted as soon as its count is zero: what its sums hold then is
-- rounding (only a card moved and removed in one transaction, which no writer does, moves a
-- coarse cell's sums by the distance it moved). Every writer holds the lock, so no other
-- transaction writes a cell meanwhile. `pinakesd catalogue drop` deletes the catalogue's cells
-- after its cards (`catalogue::store::drop_catalogue`).
CREATE OR REPLACE FUNCTION count_catalogue_cells() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NOT EXISTS (SELECT 1 FROM new_cards WHERE point IS NOT NULL) THEN RETURN NULL; END IF;
        PERFORM pg_advisory_xact_lock(73822924);
        MERGE INTO catalogue_map_cell m
            USING (SELECT l.level, floor((public.ST_X(n.point) + 180) / (360.0 / (4 << l.level)))::integer AS cx, floor((public.ST_Y(n.point) + 90) / (360.0 / (4 << l.level)))::integer AS cy,
                    n.catalogue, n.type, count(*) AS cards, sum(public.ST_X(n.point)) AS sum_lon, sum(public.ST_Y(n.point)) AS sum_lat
                FROM new_cards n CROSS JOIN (VALUES (4), (6), (8), (10), (12)) l(level)
                WHERE n.point IS NOT NULL
                GROUP BY 1, 2, 3, 4, 5) d
            ON m.level = d.level AND m.cx = d.cx AND m.cy = d.cy AND m.catalogue = d.catalogue AND m.type = d.type
        WHEN MATCHED AND m.cards + d.cards = 0 THEN DELETE
        WHEN MATCHED THEN UPDATE SET cards = m.cards + d.cards, sum_lon = m.sum_lon + d.sum_lon, sum_lat = m.sum_lat + d.sum_lat
        WHEN NOT MATCHED AND d.cards <> 0 THEN INSERT (level, cx, cy, catalogue, type, cards, sum_lon, sum_lat) VALUES (d.level, d.cx, d.cy, d.catalogue, d.type, d.cards, d.sum_lon, d.sum_lat);
    ELSE
        IF NOT EXISTS (SELECT 1 FROM old_cards WHERE point IS NOT NULL) THEN RETURN NULL; END IF;
        PERFORM pg_advisory_xact_lock(73822924);
        MERGE INTO catalogue_map_cell m
            USING (SELECT l.level, floor((public.ST_X(o.point) + 180) / (360.0 / (4 << l.level)))::integer AS cx, floor((public.ST_Y(o.point) + 90) / (360.0 / (4 << l.level)))::integer AS cy,
                    o.catalogue, o.type, -count(*) AS cards, -sum(public.ST_X(o.point)) AS sum_lon, -sum(public.ST_Y(o.point)) AS sum_lat
                FROM old_cards o CROSS JOIN (VALUES (4), (6), (8), (10), (12)) l(level)
                WHERE o.point IS NOT NULL
                GROUP BY 1, 2, 3, 4, 5) d
            ON m.level = d.level AND m.cx = d.cx AND m.cy = d.cy AND m.catalogue = d.catalogue AND m.type = d.type
        WHEN MATCHED AND m.cards + d.cards = 0 THEN DELETE
        WHEN MATCHED THEN UPDATE SET cards = m.cards + d.cards, sum_lon = m.sum_lon + d.sum_lon, sum_lat = m.sum_lat + d.sum_lat
        WHEN NOT MATCHED AND d.cards <> 0 THEN INSERT (level, cx, cy, catalogue, type, cards, sum_lon, sum_lat) VALUES (d.level, d.cx, d.cy, d.catalogue, d.type, d.cards, d.sum_lon, d.sum_lat);
    END IF;
    RETURN NULL;
END $$;
-- One card that moved: it leaves its old cells and joins its new ones (a cell both hold, at a
-- coarse level, only has its sums moved).
CREATE FUNCTION move_catalogue_cells() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    PERFORM pg_advisory_xact_lock(73822924);
    MERGE INTO catalogue_map_cell m
        USING (SELECT level, cx, cy, catalogue, type, sum(cards) AS cards, sum(lon) AS sum_lon, sum(lat) AS sum_lat FROM (
                SELECT l.level, floor((public.ST_X(c.point) + 180) / (360.0 / (4 << l.level)))::integer AS cx, floor((public.ST_Y(c.point) + 90) / (360.0 / (4 << l.level)))::integer AS cy,
                    c.catalogue, c.type, c.cards, c.cards * public.ST_X(c.point) AS lon, c.cards * public.ST_Y(c.point) AS lat
                FROM (VALUES (OLD.point, OLD.catalogue, OLD.type, -1), (NEW.point, NEW.catalogue, NEW.type, 1)) c(point, catalogue, type, cards)
                    CROSS JOIN (VALUES (4), (6), (8), (10), (12)) l(level)
                WHERE c.point IS NOT NULL) x
            GROUP BY 1, 2, 3, 4, 5) d
        ON m.level = d.level AND m.cx = d.cx AND m.cy = d.cy AND m.catalogue = d.catalogue AND m.type = d.type
        WHEN MATCHED AND m.cards + d.cards = 0 THEN DELETE
        WHEN MATCHED THEN UPDATE SET cards = m.cards + d.cards, sum_lon = m.sum_lon + d.sum_lon, sum_lat = m.sum_lat + d.sum_lat
        WHEN NOT MATCHED AND d.cards <> 0 THEN INSERT (level, cx, cy, catalogue, type, cards, sum_lon, sum_lat) VALUES (d.level, d.cx, d.cy, d.catalogue, d.type, d.cards, d.sum_lon, d.sum_lat);
    RETURN NULL;
END $$;
DROP TRIGGER catalogue_cells_updated ON catalogue_card;
CREATE CONSTRAINT TRIGGER catalogue_cells_moved AFTER UPDATE OF point, type, catalogue ON catalogue_card DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN ((OLD.point IS NOT NULL OR NEW.point IS NOT NULL) AND (OLD.point::bytea IS DISTINCT FROM NEW.point::bytea OR OLD.type IS DISTINCT FROM NEW.type OR OLD.catalogue IS DISTINCT FROM NEW.catalogue))
    EXECUTE FUNCTION move_catalogue_cells();
-- The cells the triggers before left without a card.
DELETE FROM catalogue_map_cell WHERE cards <= 0;
ALTER TABLE catalogue_map_cell ADD CONSTRAINT catalogue_map_cell_type_check CHECK (is_card_type(type)) NOT VALID;

-- What an open database said about one identifier of a catalogue card (`catalogue::enrichment`): an
-- image with its credit, and the identifier's pages elsewhere. Keyed by the identifier alone, never
-- by an OpenStreetMap object (ODbL): `keys` are the objects a Wikidata item names and `point` its
-- coordinate, from the item's own statements. A row without an image says there is none, until
-- `retry_at`: then opening a card asks again.
CREATE TABLE catalogue_enrichment (
    key text PRIMARY KEY CONSTRAINT catalogue_enrichment_key_check CHECK (key ~ '^(commons|imdb|isbn|mb|openlibrary|podcast|wikidata):.' AND octet_length(key) <= 512),
    image text CONSTRAINT catalogue_enrichment_image_check CHECK (octet_length(image) <= 2048),
    image_credit jsonb,
    links jsonb NOT NULL DEFAULT '[]' CONSTRAINT catalogue_enrichment_links_check CHECK (jsonb_typeof(links) = 'array'),
    keys text[] NOT NULL DEFAULT '{}',
    point geometry(Point,4326),
    -- The failed reads in a row.
    failures integer NOT NULL DEFAULT 0 CONSTRAINT catalogue_enrichment_failures_check CHECK (failures >= 0),
    retry_at timestamp with time zone NOT NULL,
    -- From then on its image is not shown and the row is deleted; NULL: an image without a limit.
    expires_at timestamp with time zone,
    -- A Commons file never stands without its credit.
    CONSTRAINT catalogue_enrichment_credit_check CHECK (CASE WHEN key ~ '^(commons|wikidata):' THEN (image IS NULL) = (image_credit IS NULL) ELSE image IS NOT NULL OR image_credit IS NULL END)
);
CREATE INDEX catalogue_enrichment_expires_idx ON catalogue_enrichment USING btree (expires_at) WHERE expires_at IS NOT NULL;
-- A search shows these: a write that changes what a card shows moves its revision.
CREATE TRIGGER catalogue_enrichment_revision_insert AFTER INSERT ON catalogue_enrichment FOR EACH ROW
    WHEN (NEW.image IS NOT NULL OR NEW.links <> '[]')
    EXECUTE FUNCTION bump_search_revision();
CREATE TRIGGER catalogue_enrichment_revision_update AFTER UPDATE OF image, image_credit, links, keys, point, expires_at ON catalogue_enrichment FOR EACH ROW
    WHEN ((OLD.image, OLD.image_credit, OLD.links, OLD.keys) IS DISTINCT FROM (NEW.image, NEW.image_credit, NEW.links, NEW.keys) OR NOT coalesce(OLD.point ~= NEW.point, OLD.point IS NULL AND NEW.point IS NULL)
        OR (OLD.image IS NOT NULL AND OLD.expires_at <= now()))
    EXECUTE FUNCTION bump_search_revision();
CREATE TRIGGER catalogue_enrichment_revision_delete AFTER DELETE ON catalogue_enrichment FOR EACH ROW
    WHEN (OLD.image IS NOT NULL OR OLD.links <> '[]')
    EXECUTE FUNCTION bump_search_revision();

-- A card's group key as `catalogue::join::card_key` spells it (`catalogue:<catalogue>:<source
-- id>`, a `%` or `:` in the ID percent-encoded; a test holds the two equal): the key every row
-- built from the card or related to it holds (`resource_key`, source `catalogue`).
CREATE FUNCTION catalogue_card_key(catalogue text, source_id text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$ SELECT 'catalogue:' || catalogue || ':' || replace(replace(source_id, '%', '%25'), ':', '%3A') $$;

-- The resources new, changed or removed cards name: the row of each card's link, of each `url:`
-- key, of the canonical links its keys name, and of each related link (a changed card's old and
-- new ones); and the rows built from a changed or removed card or holding its group key, whatever
-- spelling of a link gave it to them (an Apple Podcasts link with a show's name or a country in
-- it). So a fetched card's group key (Podcast Index's) leaves every row it was given to when the
-- card goes or drops the key, and a link two cards named, which joined neither, joins the one
-- left. Each statement marks its rows in ID order, so two importers rarely wait on each other. The
-- generic plan is kept (a plan made for each row would cost more than the work).
CREATE OR REPLACE FUNCTION catalogue_card_changed() RETURNS trigger
    LANGUAGE plpgsql
    SET plan_cache_mode TO 'force_generic_plan'
    AS $$ BEGIN
 INSERT INTO catalogue_join_due(resource_id)
  SELECT id FROM (
   SELECT r.id FROM resource r WHERE r.catalogue_card=NEW.id
   UNION SELECT k.resource_id FROM resource_key k WHERE k.source='catalogue' AND k.key COLLATE "C"=catalogue_card_key(OLD.catalogue,OLD.source_id)
   UNION SELECT r.id FROM resource r WHERE r.uri IN (NEW.uri,OLD.uri)
   UNION SELECT r.id FROM unnest(NEW.keys||OLD.keys) k JOIN resource r ON k LIKE 'url:%' AND r.id=substr(k,5)
   UNION SELECT r.id FROM unnest(NEW.keys||OLD.keys) k CROSS JOIN LATERAL unnest(catalogue_key_links(k)) l JOIN resource r ON r.uri=l
   UNION SELECT r.id FROM unnest(NEW.related_uris||OLD.related_uris) u JOIN resource r ON r.uri=u) x
  ORDER BY id
  ON CONFLICT (resource_id) DO UPDATE SET marked_at=clock_timestamp(),due_at=least(catalogue_join_due.due_at,now()),attempts=0;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION catalogue_cards_deleted() RETURNS trigger
    LANGUAGE plpgsql
    SET plan_cache_mode TO 'force_generic_plan'
    AS $$ BEGIN
 INSERT INTO catalogue_join_due(resource_id)
  SELECT id FROM (
   SELECT r.id FROM old_cards o JOIN resource r ON r.catalogue_card=o.id
   UNION SELECT k.resource_id FROM old_cards o JOIN resource_key k ON k.source='catalogue' AND k.key COLLATE "C"=catalogue_card_key(o.catalogue,o.source_id)
   UNION SELECT r.id FROM old_cards o JOIN resource r ON r.uri=o.uri
   UNION SELECT r.id FROM old_cards o CROSS JOIN LATERAL unnest(o.keys) k JOIN resource r ON k LIKE 'url:%' AND r.id=substr(k,5)
   UNION SELECT r.id FROM old_cards o CROSS JOIN LATERAL unnest(o.keys) k CROSS JOIN LATERAL unnest(catalogue_key_links(k)) l JOIN resource r ON r.uri=l WHERE k NOT LIKE 'url:%'
   UNION SELECT r.id FROM old_cards o CROSS JOIN LATERAL unnest(o.related_uris) u JOIN resource r ON r.uri=u) x
  ORDER BY id
  ON CONFLICT (resource_id) DO UPDATE SET marked_at=clock_timestamp(),due_at=least(catalogue_join_due.due_at,now()),attempts=0;
 RETURN NULL;
END $$;


-- ── The cards already imported ───────────────────────────────────────────────────────────────

-- The stored cards have no `ids`, and Wikidata's and MusicBrainz's are not the best known items a
-- `limit` keeps now: every catalogue imported before is imported in full once more. The daemon
-- starts these imports itself (`import_requested`), the large ones one after the other. Until a
-- catalogue's import has finished its old cards are searched as before; then those it did not read
-- are removed. A run that was under way is dropped: an import taken up half-way would finish with
-- its first cards as they were. Tranco's cards hold no identifiers: its homepages are not read
-- again.
UPDATE catalogue_state
    SET run = NULL, cursor = NULL, waiting = NULL, phase = CASE phase WHEN 'disabled' THEN phase ELSE 'idle' END,
        import_requested = 'the cards of a version before 0.3.1 have no identifiers', updated_at = now()
    WHERE catalogue <> 'tranco';
