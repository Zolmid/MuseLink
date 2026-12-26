# 本地复测与自动构建

所有命令从项目根目录执行。开发机需要 Rust 1.100.1、原生 C 编译器、Node 24 和 npm、Bash、Python 3、jq、xxd、OpenSSL 3、curl 和 shasum。依赖下载需要联网。锁定的工具和运行顺序见 [CI](../.github/workflows/ci.yml)。

## 完整本机演练

```sh
rustup target add wasm32-unknown-unknown x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo install worker-build --version '=0.10.0' --locked
for project in auth server client bootstrap; do
    cargo fmt --manifest-path "$project/Cargo.toml" -- --check
    cargo clippy --locked --manifest-path "$project/Cargo.toml" --all-targets -- -D warnings
done
cargo test --locked --manifest-path auth/Cargo.toml
cargo test --locked --manifest-path server/Cargo.toml
cargo test --locked --manifest-path client/Cargo.toml --bin muselink
cargo test --locked --manifest-path bootstrap/Cargo.toml -- --include-ignored
scripts/build-linux.sh
scripts/package-client.sh
cargo build --locked --manifest-path bootstrap/Cargo.toml --release
scripts/ci-worker.sh
```

构建脚本用 Zig 0.14.1 和 musl 生成静态 ELF，检查动态加载器和共享库依赖。`scripts/ci-mcp.sh` 在 Linux x86_64 上启动已构建程序并核对七个 MCP 工具。另一个平台的开发者可以测试对应原生 debug 程序，只向 Muse VM 发行 Linux x86_64 与 Linux ARM64（aarch64）。CI 单独对 ARM64 程序使用 QEMU 用户态模拟验证，仍需真实 ARM VM 联调。

`scripts/ci-worker.sh` 复制必要源码到独立临时目录，按锁文件安装 Wrangler，构建 Wasm，执行 `wrangler deploy --dry-run`。仅在本地应用迁移 0001–0006，使用独立回环地址和一次性管理密钥启动 Wrangler。本地演练专用的 `LEGACY_FIXTURES=1` 用来构造旧群，线上不得开启。脚本核验固定入口签名、全部七个文件和两个架构的选包结果、只读预览、同名动态路由优先级和缓存响应头，随后运行包含真实 121 秒等待的套件。默认端口 18876 与 19876，端口占用时可设 `MUSELINK_CI_PORT=19686`，检查对应的端口加 1000 也空闲。

## 逐步调试

```sh
mkdir -p server/public .local-tools
umask 077
printf 'ADMIN_TOKEN=%s\nLEGACY_FIXTURES=1\n' "$(openssl rand -hex 32)" > .local-tools/test.env
bootstrap/target/release/muselink-bootstrap stage-demo http://127.0.0.1:18876 server/public > .local-tools/test.pub
cd server
npm ci --ignore-scripts --no-audit --no-fund
npx --no-install wrangler d1 migrations apply muselink --local --persist-to ../.local-tools/local-state
npx --no-install wrangler dev --local --ip 127.0.0.1 --port 18876 --inspector-port 19876 --persist-to ../.local-tools/local-state --env-file ../.local-tools/test.env
```

另一终端执行下列命令。临时私钥只在签发进程中存在，重新签发时需更新本地测试公钥。

```sh
export MUSELINK_TEST_SERVER=http://127.0.0.1:18876
export MUSELINK_TEST_ADMIN="$(sed -n 's/^ADMIN_TOKEN=//p' .local-tools/test.env)"
bootstrap/target/release/muselink-bootstrap preview-demo "$MUSELINK_TEST_SERVER" .local-tools/test.pub
cargo test --locked --manifest-path client/Cargo.toml --test local_cloudflare -- --include-ignored --test-threads=1
unset MUSELINK_TEST_ADMIN MUSELINK_TEST_SERVER
```

## 发布边界

- GitHub Actions 使用只读权限，在 push、pull request 或手动触发时构建。保存 Linux 测试包和 Worker 的 dry-run 构建，不上传临时目录、测试密钥或生产配置。未签发的构建产物不能直接作为可信接入源。
- 生产需要受保护的独立发布环境和全新的静态文件目录。离线签发时在根目录运行 `muselink-bootstrap stage https://<可信域名> <外部私钥文件> <空的静态目录>`。使用绝对路径，私钥文件需 0600，存放在仓库和静态目录之外，将独立发布公钥通过另一条可信途径交付。签发完成后将仓库的 `server/public/_headers` 复制到该目录根部，将发布专用配置的 `assets.directory` 指向该目录，使用正式公钥复验。绝不能携带 demo 文件。
- 上线须另行批准。按[Cloudflare 核查](cloudflare.md)准备真实 D1、Room、Watch、Access、管理域和访问策略。仔细核对迁移与备份，见[回退说明](migration.md)。不把默认的生产部署命令接到自动构建中。
