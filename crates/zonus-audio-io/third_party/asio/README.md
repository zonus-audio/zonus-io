# ASIO interface headers

`asio.h`, `asiosys.h` and `iasiodrv.h` from the `common/` folder of the Steinberg ASIO SDK 2.3.5, unchanged
apart from their line ends, with the SDK's `LICENSE.txt`. Downloaded on 2026-12-25 from <https://www.steinberg.net/asiosdk>
(`ASIO-SDK_2.3.5_2026-12-10.zip`, SHA-256
`ef5c3d2d6ce0ee83adfd90dad9fc1c77a7e0e82e46218312ff610919503d8da6`).

The SDK offers two licences. This library uses it under the **GNU General Public License, version 3**.

The build does not read the headers. They are the source of two files in `src/platform/windows/asio/`:

- `bindings.rs`, the types of `asio.h`, made with bindgen 0.73.2 for 64-bit Windows. From this folder:

  ```bash
  printf '#include "asiosys.h"\n#include "asio.h"\n' > types.hpp
  bindgen types.hpp --allowlist-type 'ASIO.*|AsioTime.*' --allowlist-var 'ASIO.*|ASE_.*|kAsio.*|kASIO.*' \
    --with-derive-default -- -x c++ -std=c++14 -I. --target=x86_64-pc-windows-msvc
  ```

- `sys.rs`, whose driver interface follows `iasiodrv.h` by hand.

ASIO is a registered trademark of Steinberg Media Technologies GmbH.
