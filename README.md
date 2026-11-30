# NSS emulator

A Rust implementation of the NitroplusSystem2.0 engine used by ChäoS;HEAd. Point the runner at an existing game installation. Game assets are read in place.

## Boot and script indexing

~~~sh
cargo run -- --game-dir .. boot
cargo run --release -- --game-dir .. verify-index
~~~

The runner reads the startup path from the CP932 script section in system.ini. It indexes declarations, formal arguments, dialogue labels, inline scripts, and nested skips in the original byte buffers. In the analyzed installation, boot loads three slots with one chapter and 96 functions. The stored entry offsets for main are 445 (body), 445 (begin), and 2878 (end).

The verification command checks the source identity and index digest of each of the 260 loose scripts as an independent root. The captured digests in [the reference manifest](fixtures/native_index.tsv) come from the original x86 indexer.

## Asset lookup

From this repository, with the game in its parent directory, inspect the asset returned for a guest path.

~~~sh
cargo run -- --game-dir .. asset 'cg/bg/bg039_01_2_松濤_優愛.png'
~~~

The resolver mounts NPA v1 files by signature, searches indexed names by hash and exact bytes, and falls back to loose files. Multiple archives are mounted in filename order. Whole reads decrypt and inflate as needed. Independent seekable streams expose decrypted stored bytes and support the native end-relative seek convention.

## Testing

~~~sh
cargo test
cargo test --test installed -- --ignored
~~~

The installed tests default to the parent directory. Set the environment variable NSS_GAME_DIR to select another installation of the analyzed translation.
