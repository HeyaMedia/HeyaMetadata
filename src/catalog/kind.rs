//! What a release is when no source says: album, EP or single. It is worked
//! out on every read and never stored, so a source's own kind wins at once.

/// The kind of the release or album `i` of a query, by the end of its title and
/// else by its songs: how many, how long, and whether all are one song.
macro_rules! derived_kind {
    () => {
        r#"(CASE
      WHEN i.title ~* '(\s-\s|\s\()single\)?\s*$' THEN 'Single'
      WHEN i.title ~* '(\s-\s|\s\()ep\)?\s*$|\sep\s*$' THEN 'EP'
      ELSE (SELECT CASE
          WHEN count(*)=0 THEN NULL
          -- Versions of one song are a single, however many and long: all but
          -- one must be named a version, for parts often share one title.
          WHEN count(*)>1 AND count(DISTINCT x.song)=1
            AND count(*) FILTER (WHERE x.cut=x.name)<=1 THEN 'Single'
          WHEN bool_and(x.ms>0) THEN CASE
            WHEN count(*)<=3 AND max(x.ms)<600000 AND sum(x.ms)<1800000 THEN 'Single'
            WHEN count(*)<=6 AND sum(x.ms)<1800000 THEN 'EP'
            ELSE 'Album' END
          WHEN count(*)<=3 THEN 'Single'
          WHEN count(*)<=6 THEN 'EP'
          ELSE 'Album' END
        FROM (
          -- `cut` is the title without what names a version of it. A title of
          -- signs alone leaves nothing to compare and stays whole.
          SELECT y.ms,y.name,y.cut,
            CASE WHEN y.alike THEN coalesce(nullif(regexp_replace(y.cut,'[[:space:][:punct:]]+','','g'),''),
              y.name) ELSE y.name END AS song
          FROM (
            SELECT z.ms,z.name,z.alike,CASE WHEN z.alike AND z.name ~ '[(\[（【]|\s[-–—]\s' THEN regexp_replace(regexp_replace(z.name,
              -- A movement or a part is another song, not a version.
              '\s*[(\[（【](?![^)\]）】]*(\m(part|pt|act|no|movement|[ivx]+)\M|第))[^)\]）】]*(\m(mix|remix|remixed|rmx|edit|edited|version|ver|instrumental|inst|acoustic|live|dub|radio|extended|sped[ -]up|speed up|slowed|nightcore|karaoke|cover|demo|rework|rerub|refix|bootleg|vip|remaster|remastered|feat|featuring|ft|with)\M|ミックス|믹스|混音|ライブ|라이브|现场|インスト|カラオケ|伴奏|アコースティック|어쿠스틱|off vocal|tvサイズ)[^)\]）】]*[)\]）】]','','g'),
              '\s[-–—]\s(?!.*(\s[-–—]\s|\m(part|pt|act|no|movement|[ivx]+)\M|第)).*(\m(mix|remix|remixed|rmx|edit|edited|version|ver|instrumental|inst|acoustic|live|dub|radio|extended|sped[ -]up|speed up|slowed|nightcore|karaoke|cover|demo|rework|rerub|refix|bootleg|vip|remaster|remastered|feat|featuring|ft|with)\M|ミックス|믹스|混音|ライブ|라이브|现场|インスト|カラオケ|伴奏|アコースティック|어쿠스틱|off vocal|tvサイズ).*$','') ELSE z.name END AS cut
            FROM (
              -- Versions of one song start alike, so that most releases
              -- need no look at what names a version.
              SELECT left(min(lower(coalesce(t.title,
                  (SELECT n.title FROM items n WHERE n.id=t.song_id)))) OVER (),1)
                =left(max(lower(coalesce(t.title,
                  (SELECT n.title FROM items n WHERE n.id=t.song_id)))) OVER (),1) AS alike,
                coalesce(nullif(t.length_ms,-1),
                (SELECT s.length_ms FROM songs s WHERE s.item_id=t.song_id),0) AS ms,
                lower(coalesce(t.title,
                (SELECT n.title FROM items n WHERE n.id=t.song_id))) AS name
              FROM tracks t
              WHERE t.part=1 AND t.release_id=CASE WHEN i.kind::text='release' THEN i.id ELSE (
                -- The number of songs that most releases of the album have.
                SELECT r.item_id FROM releases r CROSS JOIN LATERAL (
                  SELECT count(*) AS songs FROM tracks u WHERE u.release_id=r.item_id AND u.part=1) u
                WHERE r.album_id=i.id AND u.songs>0
                ORDER BY count(*) OVER (PARTITION BY u.songs) DESC,u.songs,r.item_id LIMIT 1) END
            ) z
          ) y
        ) x) END)"#
    };
}

pub(super) use derived_kind;
