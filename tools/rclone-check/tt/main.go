// 時段表對照：用 rclone 原始碼裡「真正的」fs.BwTimetable.Set 與 LimitAt（原樣複製），
// 逐分鐘比對我們 Timetable::rate_at 的結果。
//
// stdin：
//   SPEC <rclone 的 bwlimit 時段字串>      （空字串＝沒有時段表）
//   Q <星期 一=0..日=6> <分鐘 0..1439> <up|-> <down|->
package main

import (
	"bufio"
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"

	"rcheck/fs"
)

func main() {
	sc := bufio.NewScanner(os.Stdin)
	sc.Buffer(make([]byte, 1<<20), 1<<20)
	var tt fs.BwTimetable
	spec := ""
	specs, queries, bad := 0, 0, 0
	shown := 0
	// 2024-01-07 是星期日；加上 rclone 的星期編號（日=0..六=6）就是當天。
	sunday := time.Date(2024, 1, 7, 0, 0, 0, 0, time.UTC)
	for sc.Scan() {
		line := sc.Text()
		if strings.HasPrefix(line, "SPEC") {
			spec = strings.TrimPrefix(strings.TrimPrefix(line, "SPEC"), " ")
			tt = nil
			if spec != "" {
				if err := tt.Set(spec); err != nil {
					fmt.Printf("rclone 拒絕我們產生的時段字串 %q: %v\n", spec, err)
					os.Exit(2)
				}
			}
			specs++
			continue
		}
		f := strings.Fields(line)
		if len(f) != 5 || f[0] != "Q" {
			continue
		}
		d, _ := strconv.Atoi(f[1])
		m, _ := strconv.Atoi(f[2])
		wantUp, wantDown := parse(f[3]), parse(f[4])
		rcloneDay := (d + 1) % 7 // 我們 一=0 … 日=6；rclone 日=0 一=1 … 六=6
		t := sunday.AddDate(0, 0, rcloneDay).Add(time.Duration(m) * time.Minute)
		slot := tt.LimitAt(t)
		gotUp, gotDown := effective(int64(slot.Bandwidth.Tx)), effective(int64(slot.Bandwidth.Rx))
		queries++
		if gotUp != wantUp || gotDown != wantDown {
			bad++
			if shown < 15 {
				shown++
				fmt.Printf("不符  星期%d %02d:%02d  我們 up=%s down=%s ／ rclone up=%s down=%s\n  字串: %s\n",
					d, m/60, m%60, show(wantUp), show(wantDown), show(gotUp), show(gotDown), spec)
			}
		}
	}
	fmt.Printf("%d 張時段表、%d 次查詢，不符 %d 次\n", specs, queries, bad)
	if bad > 0 {
		os.Exit(1)
	}
}

func parse(s string) int64 {
	if s == "-" {
		return -1
	}
	v, err := strconv.ParseInt(s, 10, 64)
	if err != nil {
		panic(err)
	}
	return v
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
