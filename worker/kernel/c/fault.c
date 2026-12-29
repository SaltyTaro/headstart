#include <linux/sched/signal.h>
#include <linux/sched/task_stack.h>

#include "virtax.h"

static vm_fault_t virtax_answer(int answer)
{
	if (answer >= 0)
		return answer;
	return answer == -ENOMEM ? VM_FAULT_OOM : VM_FAULT_SIGBUS;
}

/*
 * How a fault that must wait for room may wait: 1, with no lock held, when
 * the kernel lets it drop its lock and be retried (FAULT_FLAG_ALLOW_RETRY, as
 * user faults have and KVM's get_user_pages); 2, not at all, when it may be
 * retried but not drop its lock (RETRY_NOWAIT: KVM's asynchronous page
 * fault); 0, in place, otherwise. page_mkwrite is always called with neither
 * flag, so it is always 0 there.
 */
u32 virtax_fault_waiting(struct vm_fault *vmf)
{
	if (!(vmf->flags & FAULT_FLAG_ALLOW_RETRY))
		return 0;
	return vmf->flags & FAULT_FLAG_RETRY_NOWAIT ? 2 : 1;
}

/*
 * Drops the fault's lock (its VMA's, or the mmap_lock), as filemap does before
 * it waits. The mapping may go then, and with it the file that kept the module:
 * it is held until the fault has answered (virtax_memory_fault).
 */
void virtax_fault_release(struct vm_fault *vmf)
{
	__module_get(THIS_MODULE);
	release_fault_lock(vmf);
}

u32 virtax_fault_retry(void)
{
	return VM_FAULT_RETRY;
}

u32 virtax_fault_nopage(void)
{
	return VM_FAULT_NOPAGE;
}

/* Whether a wait of the fault's may end for any signal, not only one that kills. */
bool virtax_fault_interruptible(struct vm_fault *vmf)
{
	return vmf->flags & FAULT_FLAG_INTERRUPTIBLE;
}

/* Whether it is a kernel thread that faults: no signal ends a wait of its. */
bool virtax_fault_by_kthread(void)
{
	return current->flags & PF_KTHREAD;
}

/*
 * Whether the fault is a kernel thread's for a process that is killed or has
 * no task left: KVM faults pages in on threads of its own while a processor
 * does something else, and a virtual machine's end waits for them, as may a
 * processor's own thread that is to end. No signal reaches them, so a page
 * that does not come would hold the process's end up for as long. A kernel
 * built without memory cgroups does not say whose memory it is: there it does.
 */
bool virtax_fault_abandoned(struct vm_fault *vmf)
{
	bool abandoned = false;
#ifdef CONFIG_MEMCG
	struct task_struct *owner;

	if (!virtax_fault_by_kthread())
		return false;
	rcu_read_lock();
	owner = rcu_dereference(vmf->vma->vm_mm->owner);
	abandoned = !owner || (READ_ONCE(owner->flags) & PF_EXITING) || fatal_signal_pending(owner);
	rcu_read_unlock();
#endif
	return abandoned;
}

/*
 * Whether the fault is KVM's that has a page brought while the processor that
 * needs it does something else (async_pf_execute): made from a work queue, on
 * the memory of another process, and always as for a write, whatever the
 * processor does with the page. What it answers goes unread: the processor
 * faults again itself, as it needs the page. The fault's own flags do not say
 * whose memory it is on: page_mkwrite is called with others.
 */
bool virtax_fault_ahead(struct vm_fault *vmf)
{
	return (current->flags & PF_WQ_WORKER) && vmf->vma->vm_mm != current->mm;
}

/*
 * Every PTE of a region's mapping is made by served() itself, under the
 * page's bucket lock, with vmf_insert_page_mkwrite: a writable one only right
 * after markWritten, so that `written` and freeze, which take and protect
 * pages under the same lock, never miss it. A fault therefore always answers
 * VM_FAULT_NOPAGE, VM_FAULT_RETRY (->fault only, having waited for room with
 * its lock dropped, or not waited at all) or an error. Were it to answer 0
 * or VM_FAULT_LOCKED, the kernel would install the PTE itself
 * (finish_mkwrite_fault for page_mkwrite) after the bucket lock is
 * released, and `written` could take, protect and clear the page in
 * between: a writable PTE with neither mark, a lost page. Such an answer is
 * refused here as a bug, and so is RETRY from page_mkwrite, which the kernel
 * would take for success.
 */
static vm_fault_t virtax_installed(int answer, bool may_retry)
{
	vm_fault_t fault = virtax_answer(answer);
	vm_fault_t done = VM_FAULT_NOPAGE | VM_FAULT_ERROR | (may_retry ? VM_FAULT_RETRY : 0);

	if (WARN_ON_ONCE(!(fault & done)))
		return VM_FAULT_SIGBUS;
	return fault;
}

#ifdef VIRTAX_TEST_HOOKS
/*
 * For the module's tests: with probe_stack set, a fault fills the part of
 * its task's stack below it with a mark before it is handled, and finds the
 * deepest word that lost the mark once it is answered. stack_at_fault and
 * stack_deepest keep the most bytes of a stack found in use as a fault came
 * in and at the deepest point anything under a fault reached (interrupts
 * meanwhile included); a test writes 0 to start them again.
 */
static bool probe_stack;
module_param(probe_stack, bool, 0600);
MODULE_PARM_DESC(probe_stack, "for tests: faults measure how much of their task's stack is in use and how deep they go");
static unsigned long stack_at_fault;
module_param(stack_at_fault, ulong, 0600);
MODULE_PARM_DESC(stack_at_fault, "for tests: the most bytes of a stack in use as a fault came in, while probe_stack is set");
static unsigned long stack_deepest;
module_param(stack_deepest, ulong, 0600);
MODULE_PARM_DESC(stack_deepest, "for tests: the most bytes of a stack in use at the deepest point under a fault, while probe_stack is set");
static unsigned long stack_size = THREAD_SIZE;
module_param(stack_size, ulong, 0444);
MODULE_PARM_DESC(stack_size, "for tests: the bytes of a task's stack");

#define VIRTAX_STACK_MARK 0x5649525441585354UL
/* The mark starts this far below the fault's own frame, which uses the gap. */
#define VIRTAX_STACK_GAP 512

static void virtax_stack_keep_most(unsigned long *most, unsigned long seen)
{
	unsigned long was = READ_ONCE(*most);

	while (seen > was) {
		unsigned long found = cmpxchg(most, was, seen);

		if (found == was)
			break;
		was = found;
	}
}

/* The stack's top when the fault's stack is marked, or 0 when it is not probed. */
static noinline unsigned long virtax_stack_mark(void)
{
	unsigned long bottom = (unsigned long)task_stack_page(current);
	unsigned long top = bottom + THREAD_SIZE;
	unsigned long at = current_stack_pointer;
	unsigned long *word;

	if (!READ_ONCE(probe_stack) || at <= bottom + VIRTAX_STACK_GAP || at > top)
		return 0;
	virtax_stack_keep_most(&stack_at_fault, top - at);
	/* The lowest word is the kernel's own end-of-stack mark: it is left. */
	for (word = end_of_stack(current) + 1; (unsigned long)word < at - VIRTAX_STACK_GAP; word++)
		*word = VIRTAX_STACK_MARK;
	return top;
}

static noinline void virtax_stack_seen(unsigned long top)
{
	unsigned long *word;

	if (!top)
		return;
	for (word = end_of_stack(current) + 1; (unsigned long)word < top; word++)
		if (*word != VIRTAX_STACK_MARK)
			break;
	virtax_stack_keep_most(&stack_deepest, top - (unsigned long)word);
}

#else

/* Built without the tests' hooks (VIRTAX_MODULE_TEST_HOOKS): no fault probes its stack. */
static inline unsigned long virtax_stack_mark(void)
{
	return 0;
}

static inline void virtax_stack_seen(unsigned long top)
{
}

#endif

static vm_fault_t virtax_memory_fault(struct vm_fault *vmf)
{
	unsigned long marked = virtax_stack_mark();
	bool waits = virtax_fault_waiting(vmf) == 1;
	vm_fault_t answer = virtax_installed(virtax_fault(virtax_taken_memory(vmf->vma->vm_file), vmf->pgoff, vmf,
							  vmf->flags & FAULT_FLAG_WRITE, NULL),
					     true);

	virtax_stack_seen(marked);
	/* It waited with its lock dropped: virtax_fault_release held the module. */
	if (waits && (answer & VM_FAULT_RETRY))
		module_put(THIS_MODULE);
	return answer;
}

static vm_fault_t virtax_memory_mkwrite(struct vm_fault *vmf)
{
	unsigned long marked = virtax_stack_mark();
	vm_fault_t answer = virtax_installed(virtax_fault(virtax_taken_memory(vmf->vma->vm_file), vmf->pgoff, vmf,
							  true, vmf->page),
					     false);

	virtax_stack_seen(marked);
	return answer;
}

/*
 * Maps nothing: a fault goes on to ->fault. Its being here is what counts.
 * The kernel lets ->fault and ->page_mkwrite run under the per-VMA lock only
 * for vm_ops with a ->map_pages (vmf_can_call_fault); without one, every
 * fault on a region's mapping is retried under the process's mmap_lock, so a
 * fault that waits (for room to put pages away, or for a layer's file) holds
 * up every mmap writer of the process, and every fault queued behind that
 * writer. The fault path takes no mmap_lock and looks at no mm or other VMA:
 * after the VMA's lock it takes the bucket and global mutexes, i_mmap_rwsem
 * (read) for zaps and the page table lock, in that order. Fault-around calls
 * this under rcu_read_lock, so it must not sleep.
 */
static vm_fault_t virtax_memory_map_pages(struct vm_fault *vmf, pgoff_t start, pgoff_t end)
{
	return 0;
}

const struct vm_operations_struct virtax_memory_vm_operations = {
	.fault = virtax_memory_fault,
	.map_pages = virtax_memory_map_pages,
	.page_mkwrite = virtax_memory_mkwrite,
};
