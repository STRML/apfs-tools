package main

import (
	"context"
	"encoding/binary"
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
	noclose := flag.Bool("noclose", false, "skip sharing closure")
	live := flag.Bool("live", false, "also remove from the live volume first")
	noop := flag.Bool("noop", false, "only decode")
	livedir := flag.String("livedir", "/Fixture/", "live directory of the file")
	dump := flag.Bool("dump", false, "print evidence, change nothing")
	flag.Parse()
	ctx := context.Background()
	p := openContainer(*in, *out)
	if *dump {
		die("dump", apfs.DumpEvidence(ctx, p))
		return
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
			_, err = apfs.Modify(ctx, p, []apfs.Change{{Operation: "rm", Path: *livedir + n}}, when)
			die("live rm "+n, err)
		}
		e := apfs.FrozenEdit{Name: n, FutureXID: *future, NoTombstones: *notomb, NoClosure: *noclose}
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

// openContainer edits *out: a decoded copy of a dmg, or an existing raw disk
// (a clone the caller made) when no input is given.
func openContainer(in, out string) part {
	var f *os.File
	var size int64
	var err error
	if in == "" {
		f, err = os.OpenFile(out, os.O_RDWR, 0)
		die("open raw", err)
		info, err := f.Stat()
		die("stat", err)
		size = info.Size()
	} else {
		img, err := diskimage.Open(in)
		die("open", err)
		f, err = os.Create(out)
		die("create", err)
		size, err = io.Copy(f, io.NewSectionReader(img, 0, img.Size()))
		die("copy", err)
	}
	buf := make([]byte, 48)
	for at := int64(0); at < min(size, 1<<30); at += 512 {
		if _, err := f.ReadAt(buf, at); err == nil && string(buf[32:36]) == "NXSB" {
			blocks := binary.LittleEndian.Uint64(buf[40:])
			return part{f, at, int64(blocks) * 4096}
		}
	}
	die("container", fmt.Errorf("no NXSB"))
	return part{}
}
