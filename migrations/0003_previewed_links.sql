-- A link somebody only previewed (`POST /v1/resolve` while writing a post) and nobody referenced is
-- shown by its own card alone: no other card lists it in `also_on` or `maybe_same`, and no group
-- counts it. It is listed from its first reference on. Read at request time, so nothing stored
-- changes: this file replaces definitions and reads no row.
SET LOCAL lock_timeout = '30s';

-- Whether `link`, a resource's ID, was only ever previewed: it still has the orphan time it was
-- created with, no open catalogue has its card, and nothing else holds it, neither a reference (its
-- own or an alias's), a page that derived it, an event at it as a venue, nor an operator's group.
CREATE FUNCTION only_previewed(link text) RETURNS boolean
    LANGUAGE sql STABLE
    AS $$
 SELECT EXISTS (SELECT 1 FROM resource r WHERE r.id=link AND r.orphaned_at=r.created_at AND r.catalogue_card IS NULL
   AND NOT EXISTS (SELECT 1 FROM effective_reference f WHERE f.resource_id=r.id)
   AND NOT EXISTS (SELECT 1 FROM resource_derivation d WHERE d.child_id=r.id)
   AND NOT EXISTS (SELECT 1 FROM resource_alias a JOIN resource_derivation d ON d.child_id=a.alias_id WHERE a.root_id=r.id)
   AND NOT EXISTS (SELECT 1 FROM resource v WHERE v.venue_id=r.id)
   AND NOT EXISTS (SELECT 1 FROM occurrence o WHERE o.venue_id=r.id)
   AND NOT EXISTS (SELECT 1 FROM group_unit u JOIN group_override o USING(unit_id) WHERE u.resource_id=r.id))
$$;

-- As 0001 made them, but for the links only previewed.
CREATE OR REPLACE FUNCTION group_hint(unit text) RETURNS jsonb
    LANGUAGE sql STABLE
    AS $$
 SELECT jsonb_build_object('id',u.group_id,'size',(SELECT count(*) FROM group_unit x WHERE x.group_id=u.group_id
   AND (x.resource_id=u.resource_id OR NOT only_previewed(x.resource_id))))
 FROM group_unit u WHERE u.unit_id=unit AND u.group_id IS NOT NULL
$$;

CREATE OR REPLACE FUNCTION also_on(unit text, resource text, cap integer, members boolean, per_site boolean DEFAULT true) RETURNS jsonb
    LANGUAGE sql STABLE
    AS $$
 WITH grp AS (SELECT group_id,resource_id FROM group_unit WHERE members AND unit_id=unit AND group_id IS NOT NULL),
 -- The group's units, without those of a link somebody only previewed (the card's own stay).
 mates AS (SELECT u.unit_id,u.resource_id,grp.resource_id AS mine FROM grp JOIN group_unit u USING(group_id)
   WHERE u.resource_id=grp.resource_id OR NOT only_previewed(u.resource_id)),
 -- Before any document is read: one unit for each of up to `cap` other resources (those the card
 -- places first, then by ID), then
 -- up to `cap` more units of the card's own resource (a feed's other occurrences), and the
 -- unit itself. A resource with many units never crowds the others out.
 -- The members the card places come first (`link_release`), so the cap never cuts one on its own
 -- or the original release.
 others AS (SELECT unit_id FROM (SELECT DISTINCT ON (u.resource_id) u.unit_id,u.resource_id FROM mates u
     WHERE u.resource_id<>u.mine ORDER BY u.resource_id,u.unit_id) d
   ORDER BY coalesce((SELECT min(x.rank) FROM link_release x WHERE x.resource_id=also_on.resource AND x.link_id=d.resource_id
     AND x.expires_at>now() AND x.source NOT IN (SELECT source FROM also_on_source_off)),500),d.resource_id LIMIT cap),
 siblings AS (SELECT u.unit_id FROM grp JOIN group_unit u USING(group_id,resource_id)
   WHERE u.unit_id<>unit ORDER BY u.unit_id LIMIT cap),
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

CREATE OR REPLACE FUNCTION same_event_hint(unit text, type_path text[], n integer) RETURNS jsonb
    LANGUAGE sql STABLE
    AS $$
 SELECT CASE WHEN coalesce(type_path @> ARRAY['Event'],false) THEN coalesce((
  SELECT jsonb_agg(jsonb_build_object('id',x.id,'uri',x.uri,'host',x.host,'site',x.site,'start',x.start,'score',x.score) ORDER BY x.score DESC,x.start,x.uri)
  FROM (SELECT r.id,coalesce(nullif(o.url,''),r.uri) AS uri,r.host,r.doc->>'site' AS site,coalesce(o.start_at,r.start_at) AS start,round(p.score::numeric,2) AS score
   FROM same_event p JOIN same_event_unit u ON u.unit_id=p.other_id JOIN resource r ON r.id=u.resource_id
   LEFT JOIN occurrence o ON u.uid IS NOT NULL AND o.resource_id=u.resource_id AND o.uid=u.uid AND o.recurrence_id=u.recurrence_id
   WHERE p.unit_id=unit AND (u.uid IS NULL OR (o.uid IS NOT NULL AND r.status<>'missing'))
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
   WHERE p.resource_id=me AND r.status='ok'
   AND NOT EXISTS (SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id)
   AND NOT only_previewed(r.id)
   AND NOT EXISTS (SELECT 1 FROM group_unit a JOIN group_unit b ON b.group_id=a.group_id WHERE a.unit_id=me AND b.unit_id=p.other_id AND a.group_id IS NOT NULL)
   ORDER BY p.score DESC,r.uri LIMIT n) x),'[]'::jsonb)
$$;
