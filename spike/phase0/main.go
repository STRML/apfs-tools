package main

import (
	"context"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"
	"time"

	"github.com/deploymenttheory/go-apfs-v3/apfs"
	"github.com/deploymenttheory/go-apfs-v3/diskimage"
)

type part struct {
	f         *os.File
	off, size int64
}

func (p part) Size() int64                            { return p.size }
func (p part) ReadAt(b []byte, o int64) (int, error)  { return p.f.ReadAt(b, p.off+o) }
func (p part) WriteAt(b []byte, o int64) (int, error) { return p.f.WriteAt(b, p.off+o) }
func die(label string, err error) {
	if err != nil {
		fmt.Println("FAIL", label, err)
		os.Exit(1)
	}
}

func main() {
	in, out := flag.String("in", "", "dmg"), flag.String("out", "", "raw")
	name := flag.String("name", "", "file to remove")
	xid := flag.Uint64("xid", 0, "one snapshot")
	future := flag.Bool("future", false, "negative control")
	notomb := flag.Bool("notomb", false, "no tombstones")
	live := flag.Bool("live", false, "also remove from the live volume first")
	noop := flag.Bool("noop", false, "only decode")
	flag.Parse()
	ctx := context.Background()
	img, err := diskimage.Open(*in)
	die("open", err)
	f, err := os.Create(*out)
	die("create", err)
	_, err = io.Copy(f, io.NewSectionReader(img, 0, img.Size()))
	die("copy", err)
	var p part
	buf := make([]byte, 36)
	for _, q := range img.Partitions {
		s, err := img.Partition(q.Index)
		die("partition", err)
		_, _ = s.ReadAt(buf, 0)
		if string(buf[32:]) != "NXSB" {
			continue
		}
		for at := int64(0); at < img.Size(); at += 512 {
			if _, err := f.ReadAt(buf, at); err == nil && string(buf[32:]) == "NXSB" {
				p = part{f, at, s.Size()}
				break
			}
		}
	}
	before, err := apfs.ViewRecords(ctx, p)
	die("before", err)
	if *noop {
		fmt.Println("PASS noop views", len(before), "offset", p.off)
		return
	}
	when := time.Date(2026, 11, 30, 12, 0, 0, 0, time.UTC)
	st0, err := apfs.InspectStorage(ctx, p)
	die("storage before", err)
	fmt.Printf("free+pending before %d\n", st0.FreeBlocks+st0.PendingFreeBlocks)
	for _, n := range strings.Split(*name, ",") {
		if *live {
			_, err = apfs.Modify(ctx, p, []apfs.Change{{Operation: "rm", Path: "/Fixture/" + n}}, when)
			die("live rm "+n, err)
		}
		e := apfs.FrozenEdit{Name: n, FutureXID: *future, NoTombstones: *notomb}
		if *xid != 0 {
			e.XIDs = []apfs.XID{apfs.XID(*xid)}
		}
		report, err := apfs.EditFrozen(ctx, p, e, when)
		die("edit", err)
		fmt.Printf("edited %+v\n", report)
	}
	st, err := apfs.InspectStorage(ctx, p)
	die("InspectStorage", err)
	fmt.Printf("free+pending after %d\n", st.FreeBlocks+st.PendingFreeBlocks)
	after, err := apfs.ViewRecords(ctx, p)
	die("after", err)
	for x, b := range before {
		gone, changed, added := 0, 0, 0
		for k, v := range b {
			if w, ok := after[x][k]; !ok {
				gone++
			} else if w != v {
				changed++
			}
		}
		for k := range after[x] {
			if _, ok := b[k]; !ok {
				added++
			}
		}
		fmt.Printf("view %d: records %d gone %d changed %d added %d\n", x, len(b), gone, changed, added)
	}
	fmt.Println("PASS userspace")
}
