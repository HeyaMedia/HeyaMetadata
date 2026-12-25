-- Where a show is streamed, and the country of its network or channel.
ALTER TABLE shows ADD COLUMN web_channel text, ADD COLUMN channel_country text;
