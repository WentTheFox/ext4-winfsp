# Changelog

## [0.4.1](https://github.com/WentTheFox/ext4-winfsp/compare/ext4-winfsp-v0.4.0...ext4-winfsp-v0.4.1) (2026-12-25)


### Bug Fixes

* don't lose a metadata write to a block that held file data ([38811fe](https://github.com/WentTheFox/ext4-winfsp/commit/38811fed601b23c47230c9531de3f4240b74da7e))
* unmount cleanly when Windows shuts down or the user logs off ([b7d5fed](https://github.com/WentTheFox/ext4-winfsp/commit/b7d5fed3080f69a1a7a32c46491373a25b3db7ca))

## [0.4.0](https://github.com/WentTheFox/ext4-winfsp/compare/ext4-winfsp-v0.3.1...ext4-winfsp-v0.4.0) (2026-12-17)


### Features

* add stat, chmod and chown commands for real ext4 modes ([ec8a72d](https://github.com/WentTheFox/ext4-winfsp/commit/ec8a72dafa3523c62c0c3c63f73695153f4d5d6a))


### Performance Improvements

* stream file data and trim open-path work ([0cb3d32](https://github.com/WentTheFox/ext4-winfsp/commit/0cb3d3217881ac7ffb82e2c2d2bdefc7b1b5fba9))

## [0.3.1](https://github.com/WentTheFox/ext4-winfsp/compare/ext4-winfsp-v0.3.0...ext4-winfsp-v0.3.1) (2026-12-16)


### Bug Fixes

* **installer:** remove WinFsp mount setting on uninstall ([7d9c880](https://github.com/WentTheFox/ext4-winfsp/commit/7d9c8801c264558042bd19bc99cb45edb5cd6eb4))

## [0.3.0](https://github.com/WentTheFox/ext4-winfsp/compare/ext4-winfsp-v0.2.1...ext4-winfsp-v0.3.0) (2026-12-16)


### Features

* **winfsp:** mount drive letters through the Mount Manager ([7215b7b](https://github.com/WentTheFox/ext4-winfsp/commit/7215b7bf7ef5898de6dd1b4b95a2f91f6819b88c))

## [0.2.1](https://github.com/WentTheFox/ext4-winfsp/compare/ext4-winfsp-v0.2.0...ext4-winfsp-v0.2.1) (2026-12-16)


### Bug Fixes

* **drive-icon:** antialias the whole Explorer badge ([b32f54f](https://github.com/WentTheFox/ext4-winfsp/commit/b32f54f682f8783bbae429615f0309c3a198a81b))
* **release:** strip the package prefix when deriving the version from the tag ([478f7ef](https://github.com/WentTheFox/ext4-winfsp/commit/478f7efb9c5e791a228cb43585d414544e82fa9d))
* **site:** shrink screenshot corner radii so the borders stay intact ([350d077](https://github.com/WentTheFox/ext4-winfsp/commit/350d077e8f097aa74b149b0d42ca764c01b6150f))

## [0.2.0](https://github.com/WentTheFox/ext4-winfsp/compare/ext4-winfsp-v0.1.0...ext4-winfsp-v0.2.0) (2026-12-12)


### Features

* **site:** add GitHub Pages site built from the README ([0338f64](https://github.com/WentTheFox/ext4-winfsp/commit/0338f6401b0c5051505e816468cf74f49b0323e1))
* **site:** add light/dark mode to the Pages site ([8249e71](https://github.com/WentTheFox/ext4-winfsp/commit/8249e71fafbbedb45877d9a2d71444611d9c3b47))
* **site:** put the icon in the page title ([362f769](https://github.com/WentTheFox/ext4-winfsp/commit/362f7698472c0af731ec5e7ab1f460889ae10d70))
* **site:** use the green drive badge as the site icon ([8a81472](https://github.com/WentTheFox/ext4-winfsp/commit/8a814726da900800d314520cab9be6b45eb90425))


### Bug Fixes

* **broker:** update the old broker name when migrating the trust list ([f8cce14](https://github.com/WentTheFox/ext4-winfsp/commit/f8cce14db456cf2d5814b09885d009331047a383))
* **installer:** delete pre-rename binaries on in-place upgrades ([9c96401](https://github.com/WentTheFox/ext4-winfsp/commit/9c964014e968b1993b366285ed064b260a296469))
* **installer:** drop end anchor on trusted LIST assertion ([a207767](https://github.com/WentTheFox/ext4-winfsp/commit/a207767d287538b00a4f508a908a2045f3e59aad))
* **release:** use simple release type with TOML extra-files ([e9db71f](https://github.com/WentTheFox/ext4-winfsp/commit/e9db71fec622aa8beeb889b36a51b77f85311b81))
* **site:** drop the duplicated title from the page header ([a1327fb](https://github.com/WentTheFox/ext4-winfsp/commit/a1327fba2855e8fca3400b351ae09ec3e470fe80))
* **site:** install pandoc in the Pages build ([832e041](https://github.com/WentTheFox/ext4-winfsp/commit/832e04164b55643119145a7717aeb73905d96579))
* **site:** keep the template title, strip the README heading instead ([7d5c4fd](https://github.com/WentTheFox/ext4-winfsp/commit/7d5c4fdc3986b5c8f0e03b8d77f581399094c690))
* **site:** use the ext4-winfsp.went.tf custom domain ([76f386f](https://github.com/WentTheFox/ext4-winfsp/commit/76f386ffe676e8d59f668284cf92cf0f4265ea0b))
