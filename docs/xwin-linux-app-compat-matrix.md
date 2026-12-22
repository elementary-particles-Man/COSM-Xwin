# COSM-Xwin Linux Application Compatibility Matrix (`XWIN-REQ-COMPAT-001`)

> 最上位要求 (`P0`): **Linux 上で動作する全アプリケーションが COSM-Xwin 単体上でも動作すること**（`SCOPE_REDUCTION_ALLOWED: false`）。
> 個別アプリ専用の場当たり的修正は禁止し、プロトコル・GUI Toolkit・描画 API・デスクトップ連携の共通基盤で解消する。

更新日: `2026-12-22` / 基準コミット: `a15d6b2` (`feat/p39-first-real-desktop-20261128`)

## 1. Wayland Global / Protocol 照合（`crates/wayland-wire/src/core.rs`）

### 1.1 実装・広告済み（21 globals）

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
| `xdg_activation_v1` | 1 | Wired（今回追加） | GTK4 / Qt6 / Chrome / Electron / 端末共通の前面化トークン（単一消費・上限 256） |

### 1.2 未対応・要実装リスト（優先度順）

| 優先度 | Protocol | 主な対象アプリ / Toolkit | 状態 |
| :--- | :--- | :--- | :--- |
| P0 | `zwp_linux_dmabuf_v1` (v4/v5) | Chrome / Firefox / Electron / SDL / Vulkan / OpenGL / 動画再生 | **未実装** |
| P0 | `zwp_primary_selection_device_manager_v1` | X11/Linux 標準の中クリック貼付（全端末・エディタ・ブラウザ） | **未広告**（`core.rs` globals に未登録） |
| P0 | `wp_cursor_shape_manager_v1` | GTK4 / Qt6 / Chrome / 端末の標準カーソル | **未実装** |
| P1 | `wp_single_pixel_buffer_manager_v1` | GTK4 / wlroots 系 UI | **未実装** |
| P1 | `zwp_pointer_gestures_v1` | タッチパッド swipe / pinch / hold（ブラウザ・PDF） | **未実装** |
| P1 | `zwp_keyboard_shortcuts_inhibit_manager_v1` | VM / RDP / フルスクリーンアプリ / ゲーム | **未実装** |
| P1 | `wp_alpha_modifier_v1` | 透明度合成最適化 | **未実装** |
| P1 | `ext_session_lock_manager_v1` | ロック画面統合 | **未実装** |
| P2 | `zwlr_foreign_toplevel_manager_v1` | タスクバー・Dock・ウィンドウ切替 | **未実装** |
| P2 | `zwp_tablet_manager_v2` | Krita / GIMP / Blender（ペンタブ・液タブ） | **未実装** |
| P2 | `wp_content_type_manager_v1` | 動画 / ゲーム最適化ヒント | **未実装** |
| P2 | `wp_tearing_control_manager_v1` | 低遅延フルスクリーンゲーム | **未実装** |
| P2 | `wp_color_management_v1` | HDR / 広色域アプリ | **未実装** |
| P2 | `wp_fifo_manager_v1` / `wp_commit_timing_manager_v1` | フレームペーシング精度 | **未実装** |

## 2. X11 互換（`LeyerX11/`）

- 現状: `layerx11-common` と `x11bridge` による最小 rootless scene commit。
- 未対応: ICCCM / EWMH 完全対応、CLIPBOARD / PRIMARY / XA_TARGETS selection 変換、Xrandr、Xinput2、GLX / DRI3 経由の GPU 描画、Xwayland 統合。

## 3. 描画 API / GUI Toolkit 検証状態

| 区分 | 対象 | 検証状態 | 備考 |
| :--- | :--- | :--- | :--- |
| Host Nested Backend | `displayd` (`nested_wayland`) | Smoke PASS (`a15d6b2`) | `/run/user/1000/wayland-0` 上でダブルバッファ FD 転送確認済み。連続フレーム・両バッファ `busy` 待機再開 E2E は未実施 |
| 描画 API | CPU SHM (`wl_shm`) | Unit / Mock PASS | ARGB8888 / XRGB8888、alpha source-over、damage clipping |
| 描画 API | Vulkan (`AMD Radeon RX 7600 XT`) | Init PASS | `compute_available=true`。`zwp_linux_dmabuf_v1` 実機 zero-copy は未実装 |
| 描画 API | EGL / OpenGL / DRM-KMS Page Flip | 未検証 | `drm_kms.rs` の単体検証のみ |
| GUI Toolkit | GTK3 / GTK4 / Qt5 / Qt6 / Electron / Chrome / Firefox / SDL / GLFW / Wine | 未検証 | 個別 PASS を全互換 PASS としない |

## 4. セキュリティ境界（`xwin-sec`）

- `displayd`: `authorize_display_command()` で `SetGamma` / `SetMode` / `SecureBlank` / `ResumeBegin` / `CaptureOutput` / `StartRecord` / `StopRecord` / `SetPointerConstraints` を fail-closed ガード済み（`1964e9d`）。
- `waylandd`: `authorize_wayland_command()` 全バリアント網羅マッチ＋`authorize_ime_command()` ガード済み（`fc5471e`）。
- `xwin-sec`: `effective_trust()` 降格・正規化、`primary_surface` 所有権チェック、`RequestScreenCapture` fail-closed 化済み（`cd385d5` / `fc5471e`）。
- `xdg_activation_v1`: 発行済み単一消費トークンのみ受理し、未発行・空・二重消費・別クライアント詐称は fail-closed で無視。
