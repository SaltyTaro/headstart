const kernel = @import("kernel.zig");
const Away = @import("Away.zig");
const Chain = @import("Chain.zig");
const Layer = @import("Layer.zig");
const Memory = @import("Memory.zig");
const Region = @import("Region.zig");

const E = kernel.E;

/// A page copied up is unmapped everywhere before it is copied, not after:
/// every write to it from then on faults, waits for the bucket, and goes to
/// the own layer's copy.
const Copying = struct {
    region: *Region,
    index: u64,
    current: ?*kernel.Page,
    zapped: bool = false,
    /// Whether it was looked whether the page is mapped: if it was not, it is
    /// not since either, as the bucket is held.
    looked: bool = false,

    pub fn before(copying: *Copying, original: *kernel.Page) void {
        copying.looked = true;
        if (copying.current == null and !copying.region.isSeen(original)) return;
        copying.region.zap(copying.index, 1);
        copying.zapped = true;
    }
};

/// Has the page in memory in whichever layer it lies, and maps nothing.
fn readied(region: *Region, index: u64) Layer.Error!c_int {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    _ = try chain.below(index, chain.depth);
    return -E.IO;
}

fn served(region: *Region, index: u64, fault: *kernel.VmFault, write: bool, current: ?*kernel.Page) Layer.Error!c_int {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    if (!write) {
        const page = (try chain.below(index, chain.depth)) orelse kernel.page.zero();
        return @intCast(kernel.page.insert(fault, page, false));
    }
    var copying = Copying{ .region = region, .index = index, .current = current };
    const own = try chain.owned(index, &copying);
    if (own.displaced != null) kernel.hooks.holdCopied();
    region.markWritten(index);
    const stale = !copying.zapped and if (current) |mapped|
        mapped != own.page
    else if (own.displaced) |displaced|
        !copying.looked and region.isSeen(displaced)
    else
        false;
    if (stale) region.zap(index, 1);
    return @intCast(kernel.page.insert(fault, own.page, true));
}

/// How many pages of memory serving the fault takes, as `served` takes them:
/// one brought back from where it is put away, one read from a layer's
/// file, and for a write the one made in the own layer, unless the own layer
/// has the page already. A page held as zeros is made anew for a write; a
/// read of a page no layer has maps the zero page, which takes none.
fn needed(region: *Region, index: u64, write: bool) u64 {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    var level = chain.depth;
    var first = true;
    while (level > 0) {
        level -= 1;
        const layer = chain.layers[level];
        switch (layer.has(index)) {
            .page => |page| {
                if (!write) return 0;
                if (first) return if (page == kernel.page.zero()) 1 else 0;
                return 1;
            },
            .away => return if (write and !first) 2 else 1,
            // The fault waits for the page first, and needs no room for that.
            .to_come => return 0,
            .nothing => {},
        }
        if (layer.origin == .file and index < layer.pages and !kernel.store.isAbsent(layer.store, index)) return if (write) 2 else 1;
        first = false;
    }
    return if (write) 1 else 0;
}

fn resident(chain: *const Chain, index: u64) ?*kernel.Page {
    var level = chain.depth;
    while (level > 0) {
        level -= 1;
        const layer = chain.layers[level];
        switch (layer.has(index)) {
            .page => |page| return page,
            // What a layer below has is not what the machine sees there.
            .away, .to_come => return null,
            .nothing => {},
        }
        if (layer.origin == .file and !kernel.store.isAbsent(layer.store, index)) return null;
    }
    return null;
}

fn bringing(region: *Region, index: u64) bool {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    var level = chain.depth;
    while (level > 0) {
        level -= 1;
        switch (chain.layers[level].has(index)) {
            .away => return true,
            .page, .to_come => return false,
            .nothing => {},
        }
    }
    return false;
}

/// The layer the page at `index` is still to come into, held; null when it
/// has come since it was looked for. Under the page's bucket lock.
fn awaited(region: *Region, index: u64) ?*Layer {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    var level = chain.depth;
    while (level > 0) {
        level -= 1;
        const layer = chain.layers[level];
        switch (layer.has(index)) {
            .to_come => {
                layer.hold();
                return layer;
            },
            .page, .away => return null,
            .nothing => {},
        }
    }
    return null;
}

/// Unmaps the page at `index`, with no bucket lock held, and answers that the
/// access is to fault again.
fn unmapped(region: *Region, index: u64) c_int {
    const bucket = Region.bucketOf(index);
    kernel.lock.holdBucket(region.table, bucket);
    region.zap(index, 1);
    kernel.lock.releaseBucket(region.table, bucket);
    return @intCast(kernel.fault.nopage());
}

/// Waits for the page at `index` to come into `layer`, as the fault may wait,
/// and lets go of the layer; with no bucket lock held. Null when the fault
/// looks again, its own lock still held; else what it answers.
fn waitFor(layer: *Layer, region: *Region, index: u64, fault: *kernel.VmFault, current: ?*kernel.Page) ?c_int {
    defer layer.put();
    const coming = layer.stillComing() orelse return null;
    if (kernel.fault.isAbandoned(fault)) return -E.IO;
    // page_mkwrite can neither drop its lock nor be retried: the page is
    // unmapped, so that the access faults again through ->fault, which can.
    if (current != null) return unmapped(region, index);
    switch (kernel.fault.waiting(fault)) {
        // KVM's asynchronous page fault: the guest runs something else
        // while the page, asked for now, is on its way.
        .not_at_all => {
            coming.ask(index);
            return @intCast(kernel.fault.retry());
        },
        // Nothing of the VMA, the memory or the region is touched once the
        // lock is dropped: they may be gone. The layer is held. It is tried
        // again however the wait ends, so that a fault whose mapping changed
        // meanwhile does not wait for a page that nothing of it needs.
        .after_release => {
            const interruptible = kernel.fault.isInterruptible(fault);
            kernel.fault.release(fault);
            _ = coming.wait(layer, index, interruptible);
            return @intCast(kernel.fault.retry());
        },
        .in_place => return if (coming.wait(layer, index, false)) null else @intCast(kernel.fault.nopage()),
    }
}

/// Waits for room for `need` pages, as the fault may wait; with no bucket
/// lock held. Null when the fault goes on; else what it answers.
fn waitForRoom(need: u64, region: *Region, index: u64, fault: *kernel.VmFault, current: ?*kernel.Page) ?c_int {
    if (kernel.fault.isAbandoned(fault)) return -E.IO;
    // page_mkwrite can neither drop its lock nor be retried: the page is
    // unmapped, so that the access faults again as not present, through
    // ->fault, which can.
    if (current != null) return unmapped(region, index);
    switch (kernel.fault.waiting(fault)) {
        .not_at_all => return @intCast(kernel.fault.retry()),
        // Nothing of the VMA, the memory or the region is touched once the
        // lock is dropped: they may be gone. A kernel thread comes back
        // after one wait, to see whether the process is still there it faults
        // for: a machine that is killed may hold all the room there is, and
        // its end waits for that thread. So does a processor's thread, to see
        // whether it has a signal: its machine is to be paused then.
        .after_release => {
            const once = kernel.fault.isKernelThread() or kernel.fault.isInterruptible(fault);
            kernel.fault.release(fault);
            if (once) Away.roomSoon(need) else _ = Away.room(need);
            return @intCast(kernel.fault.retry());
        },
        .in_place => return if (Away.room(need) == 0) null else @intCast(kernel.fault.nopage()),
    }
}

fn around(memory: *Memory, region: *Region, offset: u64, index: u64, fault: *kernel.VmFault) void {
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    const first = index & ~@as(u64, Away.run_pages - 1);
    var at = first;
    while (at < first + Away.run_pages and at < region.pages) : (at += 1) {
        if (at == index) continue;
        const near = offset - index + at;
        var located: u64 = 0;
        if (memory.locate(near, &located) != region or located != at) continue;
        const page = resident(chain, at) orelse continue;
        _ = kernel.page.insertNear(fault, @as(i64, @intCast(at)) - @as(i64, @intCast(index)), page);
    }
}

export fn virtax_fault(memory: *Memory, offset: u64, fault: *kernel.VmFault, writes: bool, current: ?*kernel.Page) callconv(.c) c_int {
    var index: u64 = 0;
    const region = memory.locate(offset, &index) orelse return -E.FAULT;
    const bucket = Region.bucketOf(index);
    // KVM has a page brought ahead of the processor that needs it as if for a
    // write, whatever the processor then does. The page is had where it is, and
    // not mapped: were it, a page only read would be copied into the machine's
    // own layer. The processor faults again as it needs the page, and finds it.
    const ahead = kernel.fault.isAhead(fault);
    const write = writes and !ahead;
    while (true) {
        kernel.lock.holdBucket(region.table, bucket);
        if (Away.limited()) {
            // For what the processor does with the page, though this may be
            // KVM's thread ahead of it: that one can wait, and be left alone.
            const need = needed(region, index, writes);
            if (need != 0) {
                kernel.lock.releaseBucket(region.table, bucket);
                if (!Away.roomNow(need)) {
                    if (waitForRoom(need, region, index, fault, current)) |ended| return ended;
                }
                kernel.lock.holdBucket(region.table, bucket);
            }
        }
        const brought = bringing(region, index);
        const answer = (if (ahead) readied(region, index) else served(region, index, fault, write, current)) catch |failure| {
            const layer = if (failure == error.ToCome) awaited(region, index) else null;
            kernel.lock.releaseBucket(region.table, bucket);
            switch (failure) {
                error.OutOfMemory => return -E.NOMEM,
                error.Unreadable => return -E.IO,
                error.ToCome => if (layer) |found| {
                    if (waitFor(found, region, index, fault, current)) |ended| return ended;
                },
            }
            continue;
        };
        if (!ahead) {
            region.trail.note(index);
            if (brought) around(memory, region, offset, index, fault);
        }
        kernel.lock.releaseBucket(region.table, bucket);
        return answer;
    }
}
