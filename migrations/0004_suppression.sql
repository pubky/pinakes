-- Suppression: an operator takes one item down, and it stays down until lifted (docs/operations.md,
-- Take an item down). It changes no stored row, and it applies whole or not at all.
SET LOCAL lock_timeout = '30s';

-- One order to keep an item down, by who gave it: each source holds and lifts its own, and the item
-- is back once none holds it. `item_id` is the resource ID of the item's root link, the hash of its
-- normalized address: it is the same for a row or a card that is deleted and made again. `entry`
-- names the order in the log, and says nothing about the item.
CREATE TABLE suppression (
    item_id text NOT NULL CONSTRAINT suppression_item_id_check CHECK (item_id ~ '^[0-9a-f]{32}$'),
    source text NOT NULL CONSTRAINT suppression_source_check CHECK (source IN ('operator', 'moderation', 'nexus')),
    reason text NOT NULL CONSTRAINT suppression_reason_check CHECK (reason IN ('illegal', 'child_safety', 'copyright', 'personal_data', 'abuse', 'malware', 'spam', 'other')),
    entry uuid NOT NULL DEFAULT gen_random_uuid(),
    suppressed_at timestamp with time zone NOT NULL DEFAULT now(),
    PRIMARY KEY (item_id, source)
);

-- Every address that is down, with the item it is down for: the item's root link, its other
-- spellings (its aliases), and the catalogue card it shows with every link built from that card;
-- `uri` as the link's row or the card writes it. `card` names the card a link was built from
-- (`<catalogue>:<source_id>`), which its row forgets once the card is set apart.
-- Reads leave out an address that is here (`resource.suppressed`, `suppressed_card`).
CREATE TABLE suppression_address (
    address_id text NOT NULL CONSTRAINT suppression_address_address_id_check CHECK (address_id ~ '^[0-9a-f]{32}$'),
    item_id text NOT NULL,
    uri text NOT NULL CONSTRAINT suppression_address_uri_check CHECK (octet_length(uri) BETWEEN 1 AND 2048),
    card text,
    PRIMARY KEY (address_id, item_id, uri)
);
CREATE INDEX suppression_address_item_idx ON suppression_address USING btree (item_id);
CREATE INDEX suppression_address_uri_idx ON suppression_address USING btree (uri);
CREATE INDEX suppression_address_card_idx ON suppression_address USING btree (card) WHERE card IS NOT NULL;
-- A card may name an address that is down though no row of its own changed. As
-- `bump_search_revision`, with the path it needs where `pg_dump`'s restore sets none.
CREATE FUNCTION bump_search_revision_for_suppression() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path FROM CURRENT
    AS $$ BEGIN
    INSERT INTO search_write DEFAULT VALUES;
    RETURN NULL;
END $$;
CREATE TRIGGER suppression_address_revision BEFORE INSERT OR DELETE ON suppression_address FOR EACH STATEMENT EXECUTE FUNCTION bump_search_revision_for_suppression();

-- The catalogue cards an item is, by their place in their catalogue (`<catalogue>:<source_id>`): such
-- a card is down whatever link an import gives it, also one its catalogue deletes and makes again. An
-- order names those it finds, and a card that comes to an address that is down is named then.
CREATE TABLE suppression_card (
    card text NOT NULL,
    item_id text NOT NULL,
    PRIMARY KEY (card, item_id)
);
CREATE INDEX suppression_card_item_idx ON suppression_card USING btree (item_id);

-- What was done, for the operator and, without `item_id`, for the public log
-- (`api.suppression_log`). Rows are only added.
CREATE TABLE suppression_log (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    entry uuid NOT NULL,
    action text NOT NULL CONSTRAINT suppression_log_action_check CHECK (action IN ('suppressed', 'lifted')),
    item_id text NOT NULL,
    source text NOT NULL,
    reason text NOT NULL,
    done_at timestamp with time zone NOT NULL DEFAULT now()
);


-- ── Links ────────────────────────────────────────────────────────────────────────────────────

-- Whether the row's address is down. Set by the order and, for a row made later, as it is made.
ALTER TABLE resource ADD COLUMN suppressed boolean NOT NULL DEFAULT false;
CREATE INDEX resource_suppressed_idx ON resource USING btree (id) WHERE suppressed;

-- A link that is down is not fetched, whatever writes its row: it is parked, and due again when it
-- is lifted. Its row, references and group stay as they are.
CREATE FUNCTION park_suppressed() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
 IF TG_OP='INSERT' THEN NEW.suppressed=EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=NEW.id); END IF;
 IF NEW.suppressed THEN
  NEW.next_attempt_at='infinity'; NEW.priority_at=NULL;
 ELSIF TG_OP='UPDATE' AND OLD.suppressed AND NEW.catalogue_card IS NULL THEN
  NEW.next_attempt_at=now();
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER park_suppressed_insert BEFORE INSERT ON resource FOR EACH ROW EXECUTE FUNCTION park_suppressed();
CREATE TRIGGER park_suppressed_update BEFORE UPDATE ON resource FOR EACH ROW WHEN (NEW.suppressed OR OLD.suppressed) EXECUTE FUNCTION park_suppressed();

-- The text index reads the row again, and grouping catches up with a link that is back.
CREATE FUNCTION suppression_changed() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
 INSERT INTO search_index_queue(resource_id) VALUES (NEW.id);
 IF NOT NEW.suppressed THEN INSERT INTO group_dirty(resource_id) VALUES (NEW.id) ON CONFLICT DO NOTHING; END IF;
 RETURN NULL;
END $$;
CREATE TRIGGER resource_suppression_changed AFTER UPDATE OF suppressed ON resource FOR EACH ROW
    WHEN (OLD.suppressed IS DISTINCT FROM NEW.suppressed) EXECUTE FUNCTION suppression_changed();

-- The documents as they are read say whether the link is down, and no search unit is one that is.
CREATE OR REPLACE VIEW resource_document AS
    SELECT r.id, r.uri, r.host, r.type, r.type_path, r.name, r.category, r.point, r.start_at, r.end_at, r.venue_id,
        r.doc, r.search_text, r.resolver, r.resolved_at, r.refresh_at, r.status, r.osm_type, r.osm_id, r.suppressed
    FROM resource r
    WHERE r.osm_id IS NULL AND r.doc #>> '{venue,osm_id}' IS NULL
UNION ALL
    SELECT r.id, r.uri, r.host, r.type, r.type_path, r.name, r.category, o.point, r.start_at, r.end_at, r.venue_id,
        event_document(r.doc) AS doc, r.search_text, r.resolver, r.resolved_at, r.refresh_at, r.status, r.osm_type, r.osm_id, r.suppressed
    FROM resource r
    LEFT JOIN osm_place o ON o.osm_type = split_part(r.doc #>> '{venue,osm_id}', '/', 1)
        AND o.osm_id = CASE WHEN split_part(r.doc #>> '{venue,osm_id}', '/', 2) ~ '^[0-9]{1,18}$' THEN split_part(r.doc #>> '{venue,osm_id}', '/', 2)::bigint END
    WHERE r.osm_id IS NULL AND r.doc #>> '{venue,osm_id}' IS NOT NULL
UNION ALL
    SELECT r.id, r.uri, r.host, o.type, o.type_path, o.name, o.category, o.point, r.start_at, r.end_at, r.venue_id,
        coalesce(o.versions -> r.osm_version || jsonb_build_object('url', r.uri, 'fetched_at', (extract(epoch FROM r.resolved_at) * 1000)::bigint, 'ttl_secs', greatest(0::bigint, extract(epoch FROM r.refresh_at - r.resolved_at)::bigint)), '{}') AS doc,
        o.search_text, r.resolver, r.resolved_at, r.refresh_at, r.status, r.osm_type, r.osm_id, r.suppressed
    FROM resource r
    LEFT JOIN osm_place o ON o.osm_type = r.osm_type AND o.osm_id = r.osm_id AND r.osm_version IS NOT NULL
    WHERE r.osm_id IS NOT NULL;
CREATE OR REPLACE VIEW search_unit AS
    SELECT r.id, r.uri, r.host, r.type, r.type_path, r.name, r.category, r.point, r.start_at, r.end_at, r.venue_id,
        r.doc, r.search_text, r.resolver, r.resolved_at, r.refresh_at, r.status, r.osm_type, r.osm_id, r.id AS unit_id, NULL::jsonb AS occurrence
    FROM resource_document r
    WHERE NOT r.suppressed AND (NOT coalesce(r.type_path @> ARRAY['Event'], false) OR r.start_at IS NOT NULL OR r.doc->>'source' = 'wikipedia')
        AND NOT EXISTS (SELECT 1 FROM resource_alias a WHERE a.alias_id = r.id)
UNION ALL
    SELECT r.id, r.uri, r.host, o.doc->>'type' AS type, ARRAY(SELECT jsonb_array_elements_text(o.doc->'type_path')) AS type_path,
        o.name, NULL::text AS category, o.effective_point AS point, o.start_at, o.end_at, o.venue_id, o.document AS doc,
        o.search_text, r.resolver, r.resolved_at, r.refresh_at, r.status, NULL::text AS osm_type, NULL::bigint AS osm_id,
        md5(jsonb_build_array(r.id, o.uid, o.recurrence_id)::text) AS unit_id,
        jsonb_build_object('uid', o.uid, 'recurrence_id', nullif(o.recurrence_id, ''), 'status', o.status) AS occurrence
    FROM event_occurrence o JOIN resource r ON r.id = o.resource_id
    WHERE r.status <> 'missing' AND NOT r.suppressed;
CREATE OR REPLACE VIEW resource_unit AS
    SELECT r.id, r.uri, r.host, r.type, r.type_path, r.name, r.category, r.point, r.start_at, r.end_at, r.venue_id,
        r.doc, r.search_text, r.resolver, r.resolved_at, r.refresh_at, r.status, r.osm_type, r.osm_id, r.id AS unit_id, NULL::jsonb AS occurrence
    FROM resource_document r
    WHERE NOT r.suppressed AND (NOT coalesce(r.type_path @> ARRAY['Event'], false) OR r.start_at IS NOT NULL OR r.doc->>'source' = 'wikipedia')
        AND NOT EXISTS (SELECT 1 FROM resource_alias a WHERE a.alias_id = r.id);


-- ── Catalogue cards ──────────────────────────────────────────────────────────────────────────

-- The catalogue cards that are down, kept out of `catalogue_card`, so nothing that reads the cards
-- (search, the map, the counts, the dump, joins) has to leave them out. A card is held while
-- its link is down (`suppression_address`) or its place in its catalogue is (`suppression_card`).
-- The importers write here in place of `catalogue_card` (`divert_suppressed_card`), so a card that
-- is lifted is as its catalogue last gave it; `upstream` is false once its catalogue dropped it.
CREATE TABLE suppressed_card (LIKE catalogue_card);
ALTER TABLE suppressed_card ADD COLUMN upstream boolean NOT NULL DEFAULT true,
    ADD CONSTRAINT suppressed_card_catalogue_check CHECK (is_catalogue(catalogue)),
    ADD PRIMARY KEY (catalogue, source_id);

CREATE FUNCTION divert_suppressed_card() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ DECLARE down boolean; held boolean;
BEGIN
 SELECT EXISTS(SELECT 1 FROM suppression_address s WHERE s.uri=NEW.uri) OR EXISTS(SELECT 1 FROM suppression_card s WHERE s.card=NEW.catalogue||':'||NEW.source_id),
  EXISTS(SELECT 1 FROM suppressed_card s WHERE s.catalogue=NEW.catalogue AND s.source_id=NEW.source_id) INTO down,held;
 IF held THEN DELETE FROM suppressed_card s WHERE s.catalogue=NEW.catalogue AND s.source_id=NEW.source_id; END IF;
 IF NOT down THEN RETURN NEW; END IF;
 DELETE FROM catalogue_card c WHERE c.catalogue=NEW.catalogue AND c.source_id=NEW.source_id;
 IF FOUND THEN UPDATE catalogue_state SET cards=greatest(cards-1,0) WHERE catalogue=NEW.catalogue; END IF;
 INSERT INTO suppressed_card SELECT NEW.*,true;
 INSERT INTO suppression_card(card,item_id) SELECT NEW.catalogue||':'||NEW.source_id,s.item_id FROM suppression_address s WHERE s.uri=NEW.uri ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;
CREATE TRIGGER divert_suppressed_card_insert BEFORE INSERT ON catalogue_card FOR EACH ROW EXECUTE FUNCTION divert_suppressed_card();
CREATE TRIGGER divert_suppressed_card_update BEFORE UPDATE OF uri ON catalogue_card FOR EACH ROW WHEN (OLD.uri IS DISTINCT FROM NEW.uri) EXECUTE FUNCTION divert_suppressed_card();

-- The cards that are down are moved out of the catalogue (`$1`: of that item, NULL: of any), and
-- the text index told; the number moved. An order moves its own, `suppression::sweep` one an
-- import wrote at the same moment.
CREATE FUNCTION hold_suppressed_cards(item text) RETURNS bigint
    LANGUAGE plpgsql
    AS $$ DECLARE held catalogue_card[];
BEGIN
 SELECT array_agg(c) INTO held FROM catalogue_card c WHERE c.id IN (
  SELECT x.id FROM suppression_address s JOIN catalogue_card x ON x.uri=s.uri WHERE item IS NULL OR s.item_id=item
  UNION SELECT x.id FROM suppression_card s JOIN catalogue_card x ON x.catalogue=split_part(s.card,':',1) AND x.source_id=substr(s.card,strpos(s.card,':')+1)
  WHERE item IS NULL OR s.item_id=item);
 IF held IS NULL THEN RETURN 0; END IF;
 DELETE FROM catalogue_card WHERE id IN (SELECT h.id FROM unnest(held) h);
 DELETE FROM suppressed_card s USING unnest(held) h WHERE s.catalogue=h.catalogue AND s.source_id=h.source_id;
 INSERT INTO suppressed_card SELECT h.*,true FROM unnest(held) h;
 INSERT INTO suppression_card(card,item_id) SELECT h.catalogue||':'||h.source_id,s.item_id FROM unnest(held) h JOIN suppression_address s ON s.uri=h.uri ON CONFLICT DO NOTHING;
 INSERT INTO search_index_catalogue_queue(card_id) SELECT h.id FROM unnest(held) h;
 UPDATE catalogue_state t SET cards=greatest(t.cards-n.cards,0),updated_at=clock_timestamp() FROM (SELECT h.catalogue,count(*) AS cards FROM unnest(held) h GROUP BY 1) n WHERE t.catalogue=n.catalogue;
 RETURN cardinality(held);
END $$;
-- The cards set apart that nothing holds down any more.
CREATE VIEW freed_card AS
    SELECT c.catalogue, c.source_id FROM suppressed_card c
    WHERE NOT EXISTS (SELECT 1 FROM suppression_address s WHERE s.uri = c.uri)
        AND NOT EXISTS (SELECT 1 FROM suppression_card s WHERE s.card = c.catalogue || ':' || c.source_id);
-- They go back to their catalogue, but those it dropped meanwhile; the number freed.
CREATE FUNCTION release_suppressed_cards() RETURNS bigint
    LANGUAGE plpgsql
    AS $$ DECLARE held suppressed_card[];
BEGIN
 SELECT array_agg(c) INTO held FROM suppressed_card c JOIN freed_card f USING(catalogue,source_id);
 IF held IS NULL THEN RETURN 0; END IF;
 DELETE FROM suppressed_card s USING unnest(held) h WHERE s.catalogue=h.catalogue AND s.source_id=h.source_id;
 INSERT INTO catalogue_card(id,catalogue,source,source_id,uri,type,name,other_names,description,labels,keys,related_uris,point,fame,details,content_hash,seen_generation,updated_at,ids) OVERRIDING SYSTEM VALUE
  SELECT id,catalogue,source,source_id,uri,type,name,other_names,description,labels,keys,related_uris,point,fame,details,content_hash,seen_generation,updated_at,ids FROM unnest(held) h WHERE h.upstream;
 INSERT INTO search_index_catalogue_queue(card_id) SELECT h.id FROM unnest(held) h WHERE h.upstream;
 UPDATE catalogue_state t SET cards=t.cards+n.cards,updated_at=clock_timestamp() FROM (SELECT h.catalogue,count(*) AS cards FROM unnest(held) h WHERE h.upstream GROUP BY 1) n WHERE t.catalogue=n.catalogue;
 RETURN cardinality(held);
END $$;


-- ── What other cards say about an item that is down ──────────────────────────────────────────

-- A group's size counts the members that are shown (neither down nor only previewed); no hint
-- where only this one is left.
CREATE OR REPLACE FUNCTION group_hint(unit text) RETURNS jsonb
    LANGUAGE sql STABLE
    AS $$
 SELECT CASE WHEN g.shown>1 OR g.shown=g.held THEN jsonb_build_object('id',u.group_id,'size',g.shown) END
 FROM group_unit u CROSS JOIN LATERAL (SELECT count(*) AS held,
   count(*) FILTER (WHERE NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=x.resource_id)) AS shown
   FROM group_unit x WHERE x.group_id=u.group_id
     AND (x.resource_id=u.resource_id OR NOT only_previewed(x.resource_id))) g
 WHERE u.unit_id=unit AND u.group_id IS NOT NULL
$$;
-- A member or a derived link that is down, or a member only previewed, is no entry, and takes no
-- place under the cap.
CREATE OR REPLACE FUNCTION also_on(unit text, resource text, cap integer, members boolean, per_site boolean DEFAULT true) RETURNS jsonb
    LANGUAGE sql STABLE
    AS $$
 WITH grp AS (SELECT group_id,resource_id FROM group_unit WHERE members AND unit_id=unit AND group_id IS NOT NULL),
 -- The group's units that are not down, without those of a link somebody only previewed (the card's own stay).
 mates AS (SELECT u.unit_id,u.resource_id,u.resource_id=grp.resource_id AS mine FROM grp JOIN group_unit u USING(group_id)
   WHERE (u.resource_id=grp.resource_id OR NOT only_previewed(u.resource_id))
     AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=u.resource_id)),
 -- Before any document is read: one unit for each of up to `cap` other resources (those the card
 -- places first, then by ID), then
 -- up to `cap` more units of the card's own resource (a feed's other occurrences), and the
 -- unit itself. A resource with many units never crowds the others out.
 -- The members the card places come first (`link_release`), so the cap never cuts one on its own
 -- or the original release.
 others AS (SELECT unit_id FROM (SELECT DISTINCT ON (u.resource_id) u.unit_id,u.resource_id FROM mates u
     WHERE NOT u.mine ORDER BY u.resource_id,u.unit_id) d
   ORDER BY coalesce((SELECT min(x.rank) FROM link_release x WHERE x.resource_id=also_on.resource AND x.link_id=d.resource_id
     AND x.expires_at>now() AND x.source NOT IN (SELECT source FROM also_on_source_off)),500),d.resource_id LIMIT cap),
 siblings AS (SELECT u.unit_id FROM mates u
   WHERE u.mine AND u.unit_id<>unit ORDER BY u.unit_id LIMIT cap),
 picked AS (SELECT unit_id FROM others UNION SELECT unit_id FROM siblings UNION SELECT unit FROM grp),
 m AS (SELECT d.id,CASE WHEN d.occurrence IS NULL THEN d.uri ELSE coalesce(nullif(d.doc->>'url',''),d.uri) END AS uri,
   d.host,d.doc->>'site' AS site,d.doc->>'service' AS service,d.osm_type IS NOT NULL AS osm,d.unit_id=unit AS own,d.id=(SELECT resource_id FROM grp) AS mine,
   d.type IN ('MusicRecording','MusicAlbum','MusicGroup','MusicPlaylist') AS music,
   (SELECT f.value FROM resource_fact f WHERE f.resource_id=d.id AND f.name='album' AND f.expires_at>now()
     AND f.source NOT IN (SELECT source FROM also_on_source_off) ORDER BY f.value LIMIT 1) AS album
   FROM picked p
   CROSS JOIN LATERAL (SELECT * FROM group_member_document WHERE unit_id=p.unit_id OFFSET 0) d),
 -- The service a member's URL is on: the one its save recorded (`doc.service`) or an OSM object's
 -- OpenStreetMap. Never what a page says about itself (its `site`, its type).
 tagged AS (SELECT id,uri,min(host) AS host,min(site) AS site,
     coalesce(min(service),CASE WHEN bool_or(osm) THEN 'OpenStreetMap' END) AS service,
     bool_or(mine) AS mine,bool_or(music) AS music,min(album) AS album FROM m GROUP BY id,uri HAVING NOT bool_or(own)),
 owners AS (SELECT resource AS resource_id UNION SELECT u.resource_id FROM mates u),
 original AS (SELECT lower(min(f.value)) AS title FROM resource_fact f JOIN owners o USING(resource_id) WHERE f.name='original_album' AND f.expires_at>now()
   AND f.source NOT IN (SELECT source FROM also_on_source_off)),
 -- The services the live derived links name, before those already tagged members are dropped:
 -- two tagged spellings of one F-Droid page share its slot even when the derived link is one of them.
 services AS (SELECT DISTINCT lower(l.site) AS service FROM derived_link l JOIN owners o USING(resource_id)
   WHERE l.expires_at>now() AND l.site IS NOT NULL AND l.source NOT IN (SELECT source FROM also_on_source_off)),
 derived AS (SELECT DISTINCT ON (l.link_id) l.link_id,l.uri,l.site,l.via,l.kind,l.captured_at,
     count(*) OVER (PARTITION BY l.link_id) AS named
   FROM derived_link l JOIN owners o USING(resource_id)
   WHERE l.expires_at>now() AND l.source NOT IN (SELECT source FROM also_on_source_off)
     AND NOT EXISTS(SELECT 1 FROM owners x WHERE x.resource_id=l.link_id)
     AND NOT EXISTS(SELECT 1 FROM tagged t WHERE t.id=l.link_id)
     AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=l.link_id)
   ORDER BY l.link_id,l.seen_at DESC,l.via),
 -- Where each link sits among the card's releases (`link_release`): NULL when unplaced.
 placed AS (SELECT x.link_id,min(x.rank) AS rank FROM link_release x WHERE x.resource_id=also_on.resource
   AND x.expires_at>now() AND x.source NOT IN (SELECT source FROM also_on_source_off) GROUP BY x.link_id),
 entries AS (SELECT CASE WHEN mine THEN 1 ELSE 0 END AS o,id AS k1,uri AS k2,
     p.rank AS edition,
     CASE WHEN starts_with(lower(album),(SELECT title FROM original)) THEN -1 ELSE 0 END::bigint AS rank,
     CASE WHEN service IS NOT NULL AND (music OR lower(service) IN (SELECT service FROM services)) THEN lower(service) ELSE 'member:'||id END AS service,
     jsonb_build_object('id',id,'uri',uri,'host',host,'site',site) AS e FROM tagged LEFT JOIN placed p ON p.link_id=tagged.id
   UNION ALL SELECT 2,lower(site),uri,p.rank,-named,lower(site),jsonb_strip_nulls(jsonb_build_object('uri',uri,'site',site,'derived',true,'via',via,'kind',kind,'at',captured_at)) FROM derived LEFT JOIN placed p ON p.link_id=derived.link_id),
 -- The card's own service, by its URL alone, like a member's.
 own AS (SELECT lower(coalesce(r.doc->>'service',CASE WHEN r.osm_type IS NOT NULL THEN 'OpenStreetMap' END)) AS service,lower(r.host) AS host,
   r.type IN ('MusicRecording','MusicAlbum','MusicGroup','MusicPlaylist') AS music FROM resource r WHERE r.id=also_on.resource),
 shown AS (SELECT * FROM (SELECT *,row_number() OVER (PARTITION BY service ORDER BY coalesce(edition,500),o,rank,
     e->>'kind' IS NOT DISTINCT FROM 'pdf' OR lower(right(k2,4))='.pdf',
     length(k2),k2) AS nth FROM entries) x
   WHERE NOT per_site OR (nth=1 AND service IS DISTINCT FROM (SELECT service FROM own)
     -- Nor, on a music card, a page of its own service whose card names no service yet: one on
     -- its host, before the cap counts it.
     AND NOT coalesce((SELECT music AND service IS NOT NULL FROM own)
       AND lower(split_part(split_part(k2,'://',2),'/',1))=(SELECT host FROM own),false)))
 SELECT coalesce((SELECT jsonb_agg(e ORDER BY o,k1,k2) FROM (SELECT * FROM shown ORDER BY o,k1,k2 LIMIT cap) x),'[]'::jsonb)
$$;
-- Nor is it possibly the same event or recording (nor a link only previewed).
CREATE OR REPLACE FUNCTION same_event_hint(unit text, type_path text[], n integer) RETURNS jsonb
    LANGUAGE sql STABLE
    AS $$
 SELECT CASE WHEN coalesce(type_path @> ARRAY['Event'],false) THEN coalesce((
  SELECT jsonb_agg(jsonb_build_object('id',x.id,'uri',x.uri,'host',x.host,'site',x.site,'start',x.start,'score',x.score) ORDER BY x.score DESC,x.start,x.uri)
  FROM (SELECT r.id,coalesce(nullif(o.url,''),r.uri) AS uri,r.host,r.doc->>'site' AS site,coalesce(o.start_at,r.start_at) AS start,round(p.score::numeric,2) AS score
   FROM same_event p JOIN same_event_unit u ON u.unit_id=p.other_id JOIN resource r ON r.id=u.resource_id
   LEFT JOIN occurrence o ON u.uid IS NOT NULL AND o.resource_id=u.resource_id AND o.uid=u.uid AND o.recurrence_id=u.recurrence_id
   WHERE p.unit_id=unit AND NOT r.suppressed AND (u.uid IS NULL OR (o.uid IS NOT NULL AND r.status<>'missing'))
   AND NOT EXISTS (SELECT 1 FROM resource_alias a WHERE a.alias_id=u.resource_id)
   AND NOT only_previewed(u.resource_id)
   AND NOT EXISTS (SELECT 1 FROM group_unit a JOIN group_unit b ON b.group_id=a.group_id WHERE a.unit_id=unit AND b.unit_id=p.other_id AND a.group_id IS NOT NULL)
   ORDER BY p.score DESC,coalesce(o.start_at,r.start_at),r.id LIMIT n) x),'[]'::jsonb) END
$$;
CREATE OR REPLACE FUNCTION same_recording_hint(me text, n integer) RETURNS jsonb
    LANGUAGE sql STABLE
    AS $$
 SELECT coalesce((
  SELECT jsonb_agg(jsonb_build_object('id',x.id,'uri',x.uri,'host',x.host,'site',x.site,'start',NULL,'score',x.score) ORDER BY x.score DESC,x.uri)
  FROM (SELECT r.id,r.uri,r.host,r.doc->>'site' AS site,round(p.score::numeric,2) AS score
   FROM same_recording p JOIN resource r ON r.id=p.other_id
   WHERE p.resource_id=me AND r.status='ok' AND NOT r.suppressed
   AND NOT EXISTS (SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id)
   AND NOT only_previewed(r.id)
   AND NOT EXISTS (SELECT 1 FROM group_unit a JOIN group_unit b ON b.group_id=a.group_id WHERE a.unit_id=me AND b.unit_id=p.other_id AND a.group_id IS NOT NULL)
   ORDER BY p.score DESC,r.uri LIMIT n) x),'[]'::jsonb)
$$;
