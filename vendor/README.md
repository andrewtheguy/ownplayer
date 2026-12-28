# Patched crates

## parley

parley 0.12.0 from crates.io, the text layout of Slint 1.19.1. One line of its
`Cargo.toml` differs: the feature `complex-scripts` does nothing. Slint always
turns it on, and it brings ICU's word dictionaries for Chinese, Japanese, Thai,
Lao, Khmer and Burmese, 3.8 MB of the desktop client.

Without them:

- Chinese and Japanese look the same. Their lines may break between any two
  characters, which takes no dictionary.
- A run of Chinese or Japanese is one word to a screen reader that goes word by
  word.
- Thai, Lao, Khmer and Burmese, written without spaces, no longer wrap between
  words.

When Slint is upgraded, copy the version of parley it then uses (`cargo tree -p
s3player-desktop -i parley`) and make the same change. With the wrong version
here, cargo warns that the patch "was not used in the crate graph", and the
dictionaries are back.
