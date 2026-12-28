# AvRelay proto v1（`/live/<ch>/mpegts` 伺服端）

規格：`p2pmod/docs/avrelay-trans-protocol.md` §9。程式：`src/mpegts/proto.rs`、`src/mpegts/streamer.rs`、`src/http/server.rs`。

## 協商

- 請求 `X-AvRelay-Proto: 1` → 回 `X-Trans-Proto: 1`、`X-Trans-Gen: <gen>`，並送控制封包（PID `0x1FFE`）
- 未協商：行為不變；只有 503 多了 `Retry-After`（缺片數 × `cache.segment_duration_secs`，1–30 秒）與 `X-Buffer: <已有>/<需要>`
- 協商連線的 `min_buffer` 用 `mpegts.proto_min_buffer_segments`（預設 2）

## gen / seq

- `seq`＝快取 `seg_N.ts` 的 N
- `gen`（u32）：每頻道一個、同一程序內所有連線共用；頻道第一次被觀察時取 Unix 秒（截成 u32），之後快取 live edge 只要往回（編號重來）就 +1
- 程序重啟後 gen 會不同 → 舊 `X-Resume` 自然失效，走一般起點

## 事件對應

| 事件 | 送出時機 |
|---|---|
| `HELLO` | 連線開始（seq＝預定起點） |
| `SEGMENT` | 每片 TS 之前 |
| `GAP` | `.dur`-only／空片（dur_ms＝片長），之後下一片前必送 `DISCONT(gap)` |
| `HEARTBEAT` | 等 min_buffer、欠料 poll、GAP 空等期間每 1 秒 |
| `DISCONT` | lag jump（`lag jump`）、續傳（`resume`）、GAP 後（`gap`） |
| `RESET` | generation 重置：不斷線，從新 gen 的 safe edge 續送 |
| `BYE` | idle timeout、min_buffer timeout、讀檔失敗／無效片 → 送 BYE 後正常結束 |

## 續傳

- `X-Resume: gen=<g>;seq=<n>`：gen 相同且 `seg_(n+1)` 在快取 → 從 n+1 開始，先送 `DISCONT(resume)`
