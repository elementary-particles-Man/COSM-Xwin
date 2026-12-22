# COSM-Xwin / COSM-GPGPU 統合契約 (`XWIN-REQ-GPGPU-001`)

更新日: `2026-12-22` / 基準コミット: `38db822` (`feat/p39-first-real-desktop-20261128`)

## 1. 責務境界（重複実装の禁止）

| 層 | 担当 | 契約 |
| :--- | :--- | :--- |
| **`COSM-GPGPU`** (`cosm-gpgpu-core` / `cosm-gpgpu-cpu` / `cosm-gpgpu-vulkan`) | 汎用 GPGPU 演算・`native_dispatch`・`backend_resolver`・`resident_chain`・`kernel_boundary`・`ASM optimizer` 進化 | 実行契約と dispatch 最適化の唯一の権威 |
| **`COSM-Xwin` `crates/vulkan-backend`** | 表示・合成向け Vulkan デバイス管理、`DMA-BUF` 能力照会、`VkImage` import / 解放、`xwin-sec` / `displayd` 境界 | Linux 単体実行時のフォールバックおよび表示系 GPU 経路を維持。汎用 compute 基盤を重複実装しない |

## 2. Linux 単体実行と COSM-OS 統合の両立

- **Linux 単体実行**: `COSM-Xwin` は既存 `vulkan-backend` と CPU/SIMD フォールバックで独立起動・検証可能。
- **COSM-OS 統合時**: `COSM-Xwin` は Linux 互換モジュールとして動作し、汎用 compute / dispatch / ASM 最適化は `COSM-GPGPU` へ委譲する。
- **固定ハードウェア仮定の禁止**:
  - `VkDevice` の `DMA-BUF` 拡張（`VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`, `VK_EXT_image_drm_format_modifier`, 任意 `VK_KHR_image_format_list`）は起動時の動的拡張照会でのみ有効化する。
  - 未対応 GPU・未対応 format/modifier は常に fail-closed で拒否し、CPU/SHM 経路を破壊しない。
- **確認済み実機証跡**:
  - `AMD Radeon RX 7600 XT (RADV NAVI33)`: 必須拡張 4 種すべて `true`、`SAMPLED_IMAGE` 対応 `(format, modifier)` 22 ペア取得済み（`38db822`）。
