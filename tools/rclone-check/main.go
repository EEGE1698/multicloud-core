// 用 rclone 原始碼裡「真正的」解析函式（fs/sizesuffix.go、fs/bwtimetable.go，原樣複製）
// 去解析我們產生的速率字串，並重現 newTokenBucket 的判斷（Tx>0 才建桶）。
// stdin 每行：<up|-> <down|-> <字串>   （- 代表 None＝不限）
package main

import (
	"bufio"
	"fmt"
	"os"
	"strconv"
	"strings"

	"rcheck/fs"
)

const hugeMarker = int64(-7)

func main() {
	sc := bufio.NewScanner(os.Stdin)
	bad, total := 0, 0
	for sc.Scan() {
		f := strings.SplitN(sc.Text(), " ", 3)
		if len(f) != 3 {
			continue
		}
		total++
		wantUp, wantDown := parse(f[0]), parse(f[1])
		if wantUp == hugeMarker || wantDown == hugeMarker {
			var probe fs.BwTimetable
			if err := probe.Set(f[2]); err != nil {
				bad++
				fmt.Printf("rclone 拒絕  字串=%-26q %v\n", f[2], err)
			}
			continue
		}
		var bws fs.BwTimetable
		// rcBwlimit 做的事：bws.Set(rate)；必須剛好 1 個設定。
		if err := bws.Set(f[2]); err != nil {
			fmt.Printf("解析失敗 %-24q %v\n", f[2], err)
			bad++
			continue
		}
		if len(bws) != 1 {
			fmt.Printf("設定數量 %d≠1 %q\n", len(bws), f[2])
			bad++
			continue
		}
		bp := bws[0].Bandwidth
		// newTokenBucket：Tx>0 才建上傳桶、Rx>0 才建下載桶；其餘＝不限。
		gotUp, gotDown := effective(int64(bp.Tx)), effective(int64(bp.Rx))
		ok := gotUp == wantUp && gotDown == wantDown
		if !ok {
			bad++
			fmt.Printf("不符  字串=%-24q 要的 up=%s down=%s ／ rclone 實際 up=%s down=%s\n",
				f[2], show(wantUp), show(wantDown), show(gotUp), show(gotDown))
		}
	}
	fmt.Printf("共 %d 筆，不符 %d 筆\n", total, bad)
	if bad > 0 {
		os.Exit(1)
	}
}

// 回傳 -1 代表不限。
func parse(s string) int64 {
	if s == "-" {
		return -1
	}
	v, err := strconv.ParseUint(s, 10, 64)
	if err != nil {
		panic(err)
	}
	if v > uint64(1<<63-1) {
		return hugeMarker // 超過 int64：rclone 的 SizeSuffix 是 int64，必然被拒
	}
	return int64(v)
}

func effective(x int64) int64 {
	if x > 0 {
		return x
	}
	return -1
}

func show(x int64) string {
	if x < 0 {
		return "不限"
	}
	return strconv.FormatInt(x, 10)
}
