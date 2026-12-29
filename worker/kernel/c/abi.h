#ifndef VIRTAX_ABI_H
#define VIRTAX_ABI_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define VIRTAX_NAME_SIZE 64
#define VIRTAX_NO_SUCH_MEMORY 5
#define VIRTAX_KIND 'x'
/*
 * The number of this ABI: the ioctls and their structs, here, in abi.zig and
 * in src/abi.rs, which must all say the same. Whoever changes any of them
 * makes it one more in all three. The module will not load when abi.zig
 * says another, and programs refuse a module whose number they do not know.
 */
#define VIRTAX_ABI 3

struct virtax_open {
	char layer[VIRTAX_NAME_SIZE];
	u64 size;
	u32 failure;
	/* A layer that is read may be one not all of which is here yet. */
	u32 partly;
};

struct virtax_runs {
	u64 runs;
	u64 capacity;
	u64 count;
};

/*
 * mode VIRTAX_TAKE_OPEN takes the memory open: write() may go on laying into
 * its regions until the taker seals it (VIRTAX_MEMORY_SEAL), which a vmm
 * does before it first runs the machine. Any other take is sealed at once.
 */
#define VIRTAX_TAKE_OPEN 1

struct virtax_take {
	char memory[VIRTAX_NAME_SIZE];
	u64 size;
	u32 failure;
	u32 mode;
};

#define VIRTAX_MEMORY_TAKE _IOWR(VIRTAX_KIND, 1, struct virtax_take)
#define VIRTAX_MEMORY_SEAL _IO(VIRTAX_KIND, 3)

struct virtax_release {
	u64 first;
	u64 count;
	u64 released;
};

#define VIRTAX_MEMORY_RELEASE _IOWR(VIRTAX_KIND, 2, struct virtax_release)

#define VIRTAX_STORAGE_OUTGOING _IOWR(VIRTAX_KIND, 1, struct virtax_open)
#define VIRTAX_STORAGE_INCOMING _IOWR(VIRTAX_KIND, 2, struct virtax_open)
#define VIRTAX_STORAGE_PAGES _IOWR(VIRTAX_KIND, 3, struct virtax_runs)
#define VIRTAX_STORAGE_FINISH _IO(VIRTAX_KIND, 4)

/* The runs of pages a layer being handed in will have, as struct virtax_run, told ahead of them. */
struct virtax_run {
	u64 from;
	u64 size;
};

struct virtax_expect {
	u64 runs;
	u64 count;
};

/* The pages faults ask for, written to `pages`; waits up to wait_ms for one. */
struct virtax_wanted {
	u64 pages;
	u64 capacity;
	u64 wait_ms;
	u64 count;
};

/* Which of the 64 pages from `first` on a layer has, a bit for each, and of which of the others it does not say. */
struct virtax_has {
	u64 first;
	u64 has;
	u64 unsaid;
};

#define VIRTAX_STORAGE_EXPECT _IOWR(VIRTAX_KIND, 5, struct virtax_expect)
#define VIRTAX_STORAGE_WANTED _IOWR(VIRTAX_KIND, 6, struct virtax_wanted)
#define VIRTAX_STORAGE_HAS _IOWR(VIRTAX_KIND, 7, struct virtax_has)

#endif
