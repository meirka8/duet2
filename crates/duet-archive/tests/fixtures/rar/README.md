# RAR archives made by RAR

These ten archives come from libarchive's test suite. Nobody at Duet made or
changed them. RAR archives can only be made with RAR itself, which is not free
software, and these were put together by people who own it. Duet's tests use
them in `tests/rar_samples.rs` and `tests/rar_unpack.rs`.

- **Source:** libarchive, <https://github.com/libarchive/libarchive>, at commit
  `541e1103e9052724ee2b866fc04450e6535b8dd5`. Each file is
  `libarchive/test/<name>.uu` there, at
  `https://raw.githubusercontent.com/libarchive/libarchive/541e1103e9052724ee2b866fc04450e6535b8dd5/libarchive/test/<name>.uu`.
  libarchive keeps them uuencoded. They are kept here decoded, like the other
  fixtures, and are byte for byte what `uudecode` makes of those files.
- **Licence:** BSD-2-Clause, like libarchive's test files. `COPYING` in this
  folder is libarchive's `COPYING` from the same commit, unchanged. It says that
  the libarchive distribution as a whole is Copyright by Tim Kientzle, and it
  holds the licence text that has to go with copies.

| File | Bytes | SHA-256 | What it is |
| --- | ---: | --- | --- |
| `test_read_format_rar.rar` | 336 | `d421b86f6290aefad61b2a36737253b2b30fe27c156bd95abfc230f24fe0307e` | RAR 2.0 layout, stored: a file, a link to it, a folder with a copy of the file, an empty folder |
| `test_read_format_rar_noeof.rar` | 90 | `b42c3bdfd96eac9c3ab336b04b3b65d01a26aca099de4fae2b7d77372b83b4cc` | the first 90 bytes of the one above: the first file, and no end block |
| `test_read_format_rar_unicode.rar` | 666 | `3dc3d2a8f3f6cbfeeb6f45b3bb09fa7b2bf4b52e10e80df29217fdeaa9dbda45` | RAR 2.9 (RAR 3/4) layout: Japanese names in RAR's Unicode form and as UTF-8, a link, and one compressed file |
| `test_read_format_rar4_encrypted.rar` | 311 | `c30dc6d10e59aaab1c863afa469d188c644a22d67d6e50ac7ca887e520f5fc8b` | RAR 4: `a.txt`, `c.txt` stored; `b.txt`, `d.txt` compressed and encrypted |
| `test_read_format_rar4_solid_encrypted.rar` | 323 | `428d44a21042069bbc1891c30a66c48f55540aa37dd8b7ff92c39c5914e3a4a6` | RAR 4, solid, all four files encrypted |
| `test_read_format_rar5_compressed.rar` | 436 | `68f9d7e2662cd5bc5607ba9c6bf1edbf121cf3b08011a7d8643091791750a7c8` | RAR 5: one compressed file, `test.bin` |
| `test_read_format_rar5_multiple_files_solid.rar` | 677 | `0aa2c652c06304dedd93019663c1d52d5e85055d5fdb8045bfcc4345b90b4a0f` | RAR 5, solid: `test1.bin` to `test4.bin`, compressed |
| `test_read_format_rar5_encrypted.rar` | 391 | `72b69a1d5f5757511e683a9207166c60e91ce0846ae446b8b332b085f9e0ba48` | RAR 5: `a.txt`, `c.txt` stored; `b.txt` encrypted with the password `password`, `d.txt` with `password2` |
| `test_read_format_rar5_solid_encrypted.rar` | 475 | `307de6b76f6b7cc3a221975e14b8a6d7a6b87a30fd1ee7a0e08e4333724e5657` | RAR 5, solid, all four files encrypted with `password` |
| `test_read_format_rar5_unicode.rar` | 269 | `062c77fb1d47efbd5a468609a9c283ecb0b4cae43b0f6778935c41a975cedee9` | RAR 5: names outside the Basic Multilingual Plane, a hard link and a Windows symbolic link |

## What is in them

The tests check the contents as follows:

- **Text files.** `test text document\r\n` in the RAR 2.0 archives. `This is
  from a.txt` and so on in the encrypted ones, where the CRC-32 of each
  text matches its header. `Hello, world!` in `test_read_format_rar5_unicode.rar`.
  `kanji` in `test_read_format_rar_unicode.rar`.
- **The `.bin` files** are what libarchive's own test (`verify_data` in
  `test_read_format_rar5.c`) generates. Word *i* (0-based, 32 bits, little
  endian) is `max(0, k² − 3k + 1 + magic)` with `k = i + 1`. The magic is 0 for
  `test.bin` and 1 to 4 for `test1.bin` to `test4.bin`. The CRC-32 in each
  header matches.
- **Only the CRC-32 from its header is known** for the compressed file in
  `test_read_format_rar_unicode.rar`: 16 bytes, CRC-32 `15b6d005`.
- **The passwords.** The RAR 5 password is confirmed by the archives' check
  values, the RAR 4 one by what is unpacked. RAR 4 has no check value:
  `password` unpacks `test_read_format_rar4_solid_encrypted.rar`. The
  passwords of the encrypted files in `test_read_format_rar4_encrypted.rar`
  were not tried; they are presumably the same as in the RAR 5 one.
