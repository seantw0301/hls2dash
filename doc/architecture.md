# 架構說明

`hls2dash` 是純 Rust 的 **HLS → live egress** 服務：從 HTTP(S) HLS（MPEG-TS）拉流，再依 `output_mode` **二選一** 輸出：

- `dash` → 內部 demux → CMAF → live MPEG-DASH（`index.mpd`）
- `mpegts` → **直接** stitch HLS `.ts` 成 continuous MPEG-TS（**不經 CMAF**），路徑對齊 trans_server：`/live/<channel>/mpegts`

無 RTMP 推流埠。

## 資料流

```text
遠端 HLS (config / API)
  http(s)://…/index.m3u8 + .ts
         │
         ▼
┌─────────────────┐
│ HLS Pull Worker │  ← enable=false 即取消；失敗每 reconnect_secs 重試
└────────┬────────┘
         │
   output_mode?
    ├─ dash
    │    demux → CMAF Packager → cache/…/init.mp4 + seg_N.m4s
    │    → HTTP /live/<ch>/index.mpd
    └─ mpegts
         TsStitcher（CC rewrite + seg_N.dur）→ cache/…/seg_N.ts
         → HTTP /live/<ch>/mpegts
           (min_buffer → holdback jitter buffer → smooth paced egress)
           來源 HLS 卡頓時由磁碟 buffer 吸收，egress 在 EXTINF 內均勻切片送出
```

### mpegts 緩衝與流速

1. **Ingest**：較密的 playlist poll（`ingest_poll_factor`），啟動時多抓 holdback+min_buffer 片填滿磁碟緩衝。
2. **Buffer**：`live_holdback_segments` 讓客戶端落在 live edge 後方；`min_buffer_segments` 未滿前回 503。
3. **Egress**（`pace_egress: true`）：每片 `seg_N.ts` 在 `seg_N.dur`（EXTINF）內**分段平滑送出**——依 `egress_chunk_ms` 切成 188-byte 對齊子塊、均勻間隔寫入連線，避免整片 burst 後長睡。underrun 恢復後重新錨定節奏，不追趕多片。詳見 [mpegts-smooth-egress.md](./mpegts-smooth-egress.md)。

## 控制面

- Boot：`config.yaml` 的 `pull:` 寫入記憶體 `ChannelRegistry`
- 執行期：`/api/channels*` CRUD / enable / disable（不回寫 YAML）
- `GET /channels`：依模式回傳 `mpd` 或 `mpegts` 路徑

## Codec

僅 **H.264（AVC）+ AAC**（dash 模式 demux 時強制）。mpegts 模式原樣 stitch origin TS。

## DASH 切片策略（Origin CMAF 契約）

與 `rtmp2dash` 共用同一契約；進 **source_server／P2P** 的頻道必須 `output_mode: dash`。完整說明見 p2p repo [`doc/segment_chunk_p2p_design.md`](../../p2p/doc/segment_chunk_p2p_design.md)。

- 目標切片：`cache.segment_duration_secs` 預設 **2 秒**；video keyframe 達標後切 `seg_N.m4s`。
- 合格容差：**[1.5, 2.5]s**；超出記 metrics／可標 `degraded`。
- MPD：`SegmentTimeline`，`S@d` 取自實際 traf；timescale **1000**；`window_segments` 預設 **150**（≤5 分鐘）；`max_retain_secs`／`ttl_secs` 預設 **900**（15 分鐘），逾齡切片硬刪。
- **禁止 phantom gap**：不得把無對應 `.m4s` 的條目寫入 MPD（`inject_gap` 僅可記 metrics，不寫 `S`）。
- 世代不變量與 rtmp2dash 相同：`index.mpd` 只列出與當前 `init.mp4` 同一世代、且 `tfdt` 單調的切片。
- `GET /channels` 在 dash 模式：**`mpd` 必填**。
- mpegts + `pace_egress`：**egress 節奏旁路**，不是 Origin CMAF／P2P L0 chunk。

## 重試

任一拉流失敗 → 記錄錯誤 → sleep 全域 `reconnect_secs`（預設 3）→ 重試。僅 `enable=false` 結束 worker。

## `both` 與內建 source_server

- `both`：mpegts session 下載的每片同時交給 `hls::dash_tap`（獨立 task、有界佇列）封裝成 CMAF。佇列滿就丟片並記 gap，DASH 端任何錯誤都不影響 mpegts。
- `source.enable`：同一行程啟動 `source_server` 函式庫，直接讀磁碟上的 DASH 片段，提供 HLS／edge 推送給 P2P 機隊；埠號與權杖同獨立版。
- `hls::pacer`：DASH 端依播放速度逐 GOP 釋出，避免上游長片造成直播端跳動；積壓超過「一片上游＋4 秒」才提早送出。
- `dash::startup`：影像與聲音設定到齊前暫存樣本，每台上限 16 MiB，只從關鍵影格開始留；上游只剩聲音時不暫存。缺一種超過 10 秒印一次警告（`channel`、`missing`），之後每 5 分鐘一次，恢復時印一行 info。
- `hls::line_guard`：mpegts 拉流只跟同一條上游線路，避免多台編碼器輪流回應造成反覆重置。

## 記憶體配置器

- 正式版用 `cargo zigbuild`（musl）編譯，zig 內附的 malloc 不會把釋放後的小於 32 KB 區塊還給系統；demo1（30 台）曾累積到 2.1 GB，實際使用約每台 10 MB。
- 因此 `src/main.rs` 指定 mimalloc v2。不要拿掉 `v2`：v3 預設值在同樣測試中釋放後仍佔住大部分記憶體。
- 主機的 `/sys/kernel/mm/transparent_hugepage/enabled` 為 `always` 時，服務要設 `MIMALLOC_ALLOW_THP=0`，避免大頁撐大用量。
