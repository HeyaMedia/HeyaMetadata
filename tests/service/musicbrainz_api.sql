-- One artist with three albums, another whose name holds hers, and an artist
-- that only a shop knows.
INSERT INTO musicbrainz_updates(sequence,snapshot) VALUES (1,true);
INSERT INTO terms(id,family,code,name) VALUES
    (30001,'test type','album','Album'),(30002,'test type','single','Single'),
    (30003,'test status','official','Official');
INSERT INTO items(uuid,kind,title,sort_title,date)
    SELECT format('00000000-0000-4000-8000-%s',lpad(n::text,12,'0'))::uuid,kind::item_kind,title,sort,date
    FROM (VALUES
        (1,'artist','Ada Lane','Lane, Ada','1990'),
        (2,'artist','The Ada Lane Tribute Band','Ada Lane Tribute Band, The',NULL),
        (3,'artist','Shop Only','Shop Only',NULL),
        (10,'album','First Light',NULL,'2020-05-01'),
        (11,'album','Second Light',NULL,'2026-12-02'),
        (12,'album','One Song',NULL,'2027-01-01'),
        (20,'release','First Light',NULL,'2020-05-01'),
        (30,'song','Morning',NULL,'2020-05-01'),
        (31,'song','Why/Not (Live)',NULL,'2020-05-01'),
        (40,'label','Small Label','Small Label',NULL)
    ) t(n,kind,title,sort,date);
INSERT INTO musicbrainz_records(item_id,sequence) SELECT id,1 FROM items WHERE title<>'Shop Only';
INSERT INTO artists(item_id) SELECT id FROM items WHERE kind='artist';
INSERT INTO labels(item_id) SELECT id FROM items WHERE kind='label';
INSERT INTO titles(item_id,provider,type,title)
    SELECT id,'musicbrainz','name','Lady A' FROM items WHERE title='Ada Lane';
INSERT INTO websites(item_id,provider,type,url)
    SELECT id,'musicbrainz','official homepage','https://ada.example/' FROM items WHERE title='Ada Lane';
INSERT INTO genres(id,type,name) VALUES (1000000,'tag','quiet');
INSERT INTO item_genres(item_id,genre_id,votes,provider)
    SELECT id,1000000,3,'musicbrainz' FROM items WHERE title='Ada Lane';
INSERT INTO artist_credits(id) VALUES (1000000);
INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
    SELECT 1000000,id,0,title FROM items WHERE title='Ada Lane';
-- "Morning" is sung by the band, which only the song says.
INSERT INTO artist_credits(id) VALUES (1000001);
INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name)
    SELECT 1000001,id,0,title FROM items WHERE title='The Ada Lane Tribute Band';
INSERT INTO albums(item_id,artist_credit_id,type_id)
    SELECT id,1000000,CASE title WHEN 'One Song' THEN 30002 ELSE 30001 END FROM items WHERE kind='album';
INSERT INTO releases(item_id,album_id,artist_credit_id,status_id,barcode)
    SELECT r.id,a.id,1000000,30003,'012345678905'
    FROM items r JOIN items a ON a.title=r.title AND a.kind='album' WHERE r.kind='release';
INSERT INTO release_labels(release_id,label_id,position,catalog_number)
    SELECT r.id,l.id,0,'SL 1' FROM items r,items l WHERE r.kind='release' AND l.kind='label';
INSERT INTO songs(item_id,artist_credit_id,length_ms,isrcs)
    SELECT id,CASE title WHEN 'Morning' THEN 1000001 ELSE 1000000 END,200000,CASE WHEN title<>'Morning' THEN ARRAY['QQAAA2600001'] END
    FROM items WHERE kind='song';
INSERT INTO discs(id,release_id,track_count,position)
    SELECT 1000000,id,2,1 FROM items WHERE kind='release';
INSERT INTO tracks(release_id,disc_id,song_id,position)
    SELECT r.id,1000000,s.id,CASE s.title WHEN 'Morning' THEN 1 ELSE 2 END
    FROM items r,items s WHERE r.kind='release' AND s.kind='song';
