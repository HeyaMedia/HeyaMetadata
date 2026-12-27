# Viewing orders

This folder holds the viewing orders of Heya for film and TV franchises, with one YAML file for each franchise.
The build compiles them into the service, so a new file needs a build.

The service reads them together with the packs of
[jellyfin-doomsday](https://github.com/tjklint/jellyfin-doomsday/tree/main/packs).
A file here with the same `key` as a pack adds its orders to that franchise. An
order with the same `name` (or `key`) as one of the pack replaces it.

Do not copy a pack into this folder: the packs are GPL-3.0.

## Add a franchise

Create `viewing-orders/<key>.yaml`:

```yaml
key: example
name: Example Saga
titles:
  first:
    type: movie
    title: The First Film
    year: 1990
    tmdb: 1000001
    imdb: tt0000001
  series:
    type: tv
    title: The Series
    year: 1995
    tmdb: 1000002
    seasons: [1, 2]
  opening:
    type: tv
    title: The Series
    year: 1997
    tmdb: 1000002
    seasons: [3]
    episodes: { from: 1, to: 5 }
  rest:
    type: tv
    title: The Series
    year: 1997
    tmdb: 1000002
    seasons: [3]
    episodes: { from: 6 }
orders:
  - key: release
    name: Release order
    entries: [first, series, opening, rest]
  - key: chronological
    name: Story order
    description: As it happens in the story
    entries: [series, opening, first, rest]
```

- `titles` names each film or show once. `orders` lists them by those names.
- `type` is `movie` or `tv`. Give at least one of `tmdb`, `imdb` and `tvdb`.
  They are tried in that order.
- `title` and `year` check the ID: the item that the service finds must have this title (or one
  of its other titles) and this year, or one year off. If not, the title is left
  out and logged. The service never searches by name here.
- `seasons` limits a show to those seasons. Without it, the entry is the show.
- `episodes` needs exactly one season. Without `to`, it runs to the season's end.
- The order with the key `release` comes first. The others keep the file's order.
