# NSS emulator

A Rust implementation of the NitroplusSystem2.0 engine used by ChäoS;HEAd. Point the runner at an existing game installation. Game assets are read in place.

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
