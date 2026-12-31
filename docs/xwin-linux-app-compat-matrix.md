# COSM-Xwin Linux Application Compatibility Matrix (`XWIN-REQ-COMPAT-001`)

> 最上位要求 (`P0`): **Linux 上で動作する全アプリケーションが COSM-Xwin 単体上でも動作すること**（`SCOPE_REDUCTION_ALLOWED: false`）。
> 個別アプリ専用の場当たり的修正は禁止し、プロトコル・GUI Toolkit・描画 API・デスクトップ連携の共通基盤で解消する。

更新日: `2027-01-01` / 基準コミット: `95afc15` (`feat/p39-first-real-desktop-20261128`)

## 1. Wayland Global / Protocol 照合（`crates/wayland-wire/src/core.rs`）

> 表中の「Wire 状態」は isolated unit/wire 検証、「実機動作」は実 host Wayland / 実クライアントでの E2E を示す。広告済み（Wire）と実機動作済みを混同しない。

### 1.1 実装・広告済み（23 globals）

| Global | Version | 状態 | 備考 |
| :--- | :--- | :--- | :--- |
| `wl_compositor` | 4 | Wired | surface / region commit |
| `wl_shm` | 1 | Wired | ARGB8888 / XRGB8888 |
| `wl_seat` | 7 | Partial | pointer / keyboard。touch / tablet 未対応 |
| `xdg_wm_base` | 6 | Wired | `xdg_surface` / `xdg_toplevel` / `xdg_popup` |
| `wl_data_device_manager` | 3 | Wired | clipboard / DnD wire 状態機械 |
| `wl_subcompositor` | 1 | Wired | subsurface 親子 commit |
| `zwp_text_input_manager_v3` | 1 | Wired | IME text-input |
| `zwp_input_method_manager_v2` | 1 | Wired | IME input-method |
| `wp_viewporter` | 1 | Wired | crop / scale |
| `wp_fractional_scale_manager_v1` | 1 | Wired | HiDPI fractional scale |
| `zxdg_decoration_manager_v1` | 1 | Wired | SSD / CSD negotiation |
| `wp_presentation` | 1 | Wired | deferred feedback 契約統合済み |
| `zxdg_output_manager_v1` | 3 | Wired | 論理出力情報 |
| `zwlr_output_manager_v1` | 4 | Wired | 出力構成管理 |
| `zwlr_screencopy_manager_v1` | 3 | Wired | 画面コピー（`xwin-sec` 境界連動） |
| `ext_image_copy_capture_manager_v1` | 1 | Wired | 画面キャプチャ |
| `zwlr_layer_shell_v1` | 4 | Wired | パネル・ランチャー・オーバーレイ |
| `zwp_idle_inhibit_manager_v1` | 1 | Wired | 動画再生等のスリープ抑止 |
| `zwp_relative_pointer_manager_v1` | 1 | Wired | 相対ポインタ（3D/ゲーム） |
| `zwp_pointer_constraints_v1` | 1 | Wired | lock / confine |
| `xdg_activation_v1` | 1 | Wire・`ProtocolSpec`・`dispatch()` E2E 済み（実クライアント未実施） | OS CSPRNG 128-bit token、TTL 30s、単一消費、上限 256、`wl_seat` / `wl_surface` 型検証、`p13_protocol_spec()` 登録・`p0_advertised_globals_dispatch_e2e` PASS |
| `wp_cursor_shape_manager_v1` | 1 | Wire・`ProtocolSpec`・`dispatch()` E2E 済み（実クライアント未実施） | `wl_pointer` 型検証、shape enum `1..=35`、`p13_protocol_spec()` 登録。`get_tablet_tool_v2` は fail-closed 拒否 |
| `zwp_primary_selection_device_manager_v1` | 1 | Wire・`ProtocolSpec`・`dispatch()` E2E 済み（実クライアント未実施） | source/device/offer、`wl_seat`/`source` 型検証、MIME 上限 64、`p13_protocol_spec()` 登録 |

### 1.2 未対応・要実装リスト（優先度順）

| 優先度 | Protocol | 主な対象アプリ / Toolkit | 状態 |
| :--- | :--- | :--- | :--- |
| P0 | `zwp_linux_dmabuf_v1` (v4/v5) | Chrome / Firefox / Electron / SDL / Vulkan / OpenGL / 動画再生 | **検証・状態機械・内部 bridge・実機 RADV 往復 E2E 済み（未広告）**（`linux_dmabuf.rs` + `displayd/src/dmabuf_bridge.rs` + `vulkan-backend`: `ADMIN-DMABUF-001` quarantine 所有権修正、`reap_quarantined_dmabuf`、`XRGB`/`ARGB` 正規化、FD extent 検証、`VK_QUEUE_FAMILY_EXTERNAL` acquire/release、`DMA_BUF_IOCTL_SYNC` / `EXPORT_SYNC_FILE` 実機 `rc=0`、繰り返し書き込み再利用 `reuse_write_match=true`。`advertise_only_supported_capabilities` に従い、実クライアント GPU 描画 E2E 成立まで global 非広告） |
| P1 | `wp_single_pixel_buffer_manager_v1` | GTK4 / wlroots 系 UI | **`ProtocolSpec`・`dispatch()`・`wl_surface.attach` / `wl_buffer.destroy` 配線済み（未広告）**（`single_pixel_buffer.rs`: premultiplied RGBA、上限 1024。実描画接続まで非広告） |
| P1 | `zwp_pointer_gestures_v1` | タッチパッド swipe / pinch / hold（ブラウザ・PDF） | **状態機械実装済み（未広告）**（`pointer_gestures.rs`: swipe/pinch/hold バインド、上限 256、`wl_pointer` 破棄時クリーンアップ。イベント配信接続まで非広告） |
| P1 | `zwp_keyboard_shortcuts_inhibit_manager_v1` | VM / RDP / フルスクリーンアプリ / ゲーム | **状態機械実装済み（未広告）**（`keyboard_shortcuts_inhibit.rs`: `(surface, seat)` 重複拒否、上限 128、`active` 状態管理、surface/seat 破棄時クリーンアップ。Authority/フォーカス接続まで非広告） |
| P1 | `wp_alpha_modifier_v1` | 透明度合成最適化 | **状態機械実装済み（未広告）**（`alpha_modifier.rs`: `already_constructed` 検証、上限 1024、u32 multiplier → u8 スケール変換、surface 破棄時クリーンアップ。合成経路接続まで非広告） |
| P1 | `ext_session_lock_manager_v1` | ロック画面統合 | **状態機械実装済み（未広告）**（`session_lock.rs`: 単一 lock、`output_already_locked`、`invalid_unlock` fail-closed。ロック画面表示・入力 Authority 接続まで非広告） |
| P2 | `zwlr_foreign_toplevel_manager_v1` | タスクバー・Dock・ウィンドウ切替 | **状態機械実装済み（未広告）**（`foreign_toplevel.rs`: title/app_id/state 管理、上限 512。`xdg_toplevel` 連携まで非広告） |
| P2 | `zwp_tablet_manager_v2` | Krita / GIMP / Blender（ペンタブ・液タブ） | **状態機械実装済み（未広告）**（`tablet.rs`: seat/tool 管理、pressure 範囲検証、seat 破棄時クリーンアップ。evdev 連携まで非広告） |
| P2 | `wp_content_type_manager_v1` | 動画 / ゲーム最適化ヒント | **状態機械実装済み（未広告）**（`content_type.rs`: none/photo/video/game 検証、上限 1024、`already_constructed`。出力最適化接続まで非広告） |
| P2 | `wp_tearing_control_manager_v1` | 低遅延フルスクリーンゲーム | **状態機械実装済み（未広告）**（`tearing_control.rs`: vsync/async 検証、上限 256、`tearing_control_exists`。DRM/KMS async flip 接続まで非広告） |
| P2 | `wp_color_management_v1` | HDR / 広色域アプリ | **状態機械実装済み（未広告）**（`color_management.rs`: primaries/transfer function enum 検証、上限 512。HDR パイプライン接続まで非広告） |
| P2 | `wp_fifo_manager_v1` / `wp_commit_timing_manager_v1` | フレームペーシング精度 | **状態機械実装済み（未広告）**（`fifo.rs`, `commit_timing.rs`: barrier 状態・nsec/overflow 検証、上限 512。スケジューラ接続まで非広告） |

## 2. X11 互換（`LeyerX11/`）

- 現状: `layerx11-common` と `x11bridge` による最小 rootless scene commit に加え、`atoms.rs` で EWMH `_NET_WM_WINDOW_TYPE_*` / `_NET_WM_STATE_*` 往復変換と `XA_TARGETS` ↔ MIME マッピング（重複排除・上限 64）を追加済み。
- 未対応: 実 X11 サーバー/Xwayland 上での ICCCM / EWMH 完全処理、実 CLIPBOARD / PRIMARY FD 転送、Xrandr、Xinput2、GLX / DRI3 経由の GPU 描画。

## 3. 描画 API / GUI Toolkit 検証状態

| 区分 | 対象 | 検証状態 | 備考 |
| :--- | :--- | :--- | :--- |
| Host Nested Backend | `displayd` (`nested_wayland`) | Smoke PASS (`a15d6b2`) | `/run/user/1000/wayland-0` 上でダブルバッファ FD 転送確認済み。連続フレーム・両バッファ `busy` 待機再開 E2E は未実施 |
| 描画 API | CPU SHM (`wl_shm`) | Unit / Mock PASS | ARGB8888 / XRGB8888、alpha source-over、damage clipping |
| 描画 API | Vulkan (`AMD Radeon RX 7600 XT`) | Real DMA-BUF Reuse-Write E2E PASS (`4c5c77c`) | 必須拡張 4 種 `true`、modifier **22 ペア** 実取得済み。実機 GPU で `DMA_BUF_IOCTL_SYNC` (`rc_start=0 rc_end=0`)、`DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (`rc=0 sync_fd_valid=true`)、既知パターン書き込み -> import (`dedicated=true`, `fd_bits=0x104`, `img_bits=0x7ad`) -> `VK_QUEUE_FAMILY_EXTERNAL` QFOT acquire (`GENERAL -> TRANSFER_SRC_OPTIMAL`) -> GPU copy readback (**4,096 画素 `exact_match=true`**) -> QFOT release -> 同一バッファへの別パターン上書き -> 再取得 readback (**`reuse_match=true reuse_write_match=true`**) -> 有限 fence / quarantine 保全・非ブロッキング reap・予算復元 **E2E PASS**。実クライアント GPU 描画成立後の `zwp_linux_dmabuf_v1` global 広告は次工程 |
| 描画 API | EGL / OpenGL / DRM-KMS Page Flip | 未検証 | `drm_kms.rs` の単体検証のみ |
| GUI Toolkit | GTK3 / GTK4 / Qt5 / Qt6 / Electron / Chrome / Firefox / SDL / GLFW / Wine | 未検証 | 個別 PASS を全互換 PASS としない |

## 4. セキュリティ境界（`xwin-sec`）

- `displayd`: `authorize_display_command()` で `SetGamma` / `SetMode` / `SecureBlank` / `ResumeBegin` / `CaptureOutput` / `StartRecord` / `StopRecord` / `SetPointerConstraints` を fail-closed ガード済み（`1964e9d`）。
- `waylandd`: `authorize_wayland_command()` 全バリアント網羅マッチ＋`authorize_ime_command()` ガード済み（`fc5471e`）。
- `xwin-sec`: `effective_trust()` 降格・正規化、`primary_surface` 所有権チェック、`RequestScreenCapture` fail-closed 化済み（`cd385d5` / `fc5471e`）。
- `xdg_activation_v1`: 発行済み単一消費トークンのみ受理し、未発行・空・二重消費・別クライアント詐称は fail-closed で無視。
