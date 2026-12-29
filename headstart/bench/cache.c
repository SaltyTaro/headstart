// A cache that is asked from outside its machine, also while the machine sleeps and wakes.
//
//   cache fill ADDRESS KEYS                     gives a Valkey or Redis server KEYS keys of 1,000 bytes, made from their number
//   cache ask ADDRESS KEYS FROM SECONDS RATE    RATE requests a second come from the time FROM on (in seconds since 1970), at even
//                                               distances and whatever became of those before, each for one key over a connection
//                                               of its own that is tried again for as long as nobody answers
//
// They ask as people do of caches: for a few keys most of the time (Zipf's law with 0.99, as in YCSB), which lie anywhere in the
// memory. Which keys are popular stays; what is asked for is drawn anew each time. `ask` says one line of JSON: how many
// answers were not what was written, and for each request when it came and how long it waited, in seconds from FROM on.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define SIZE 1000
#define MOST 10000

static struct sockaddr_in server;
static uint64_t keys, wrong;
static double from, rate, waited[MOST];

static uint64_t mixed(uint64_t x)
{
	x += 0x9e3779b97f4a7c15ull;
	x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ull;
	x = (x ^ (x >> 27)) * 0x94d049bb133111ebull;
	return x ^ (x >> 31);
}

static double now(void)
{
	struct timespec t;
	clock_gettime(CLOCK_REALTIME, &t);
	return t.tv_sec + t.tv_nsec / 1e9;
}

static void value(uint64_t key, char *into)
{
	uint64_t word = mixed(key);
	for (int i = 0; i < SIZE; i += 8, word = word * 6364136223846793005ull + 1442695040888963407ull)
		memcpy(into + i, &word, 8);
}

// Connects within 50 ms, or not at all.
static int connected(void)
{
	int one = 1, error = 0;
	socklen_t len = sizeof(error);
	int to = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
	if (to < 0)
		return -1;
	if (connect(to, (struct sockaddr *)&server, sizeof(server)) && errno != EINPROGRESS)
		goto no;
	struct pollfd ready = { .fd = to, .events = POLLOUT };
	if (poll(&ready, 1, 50) != 1 || getsockopt(to, SOL_SOCKET, SO_ERROR, &error, &len) || error)
		goto no;
	fcntl(to, F_SETFL, 0);
	setsockopt(to, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
	struct timeval patience = { .tv_sec = 30 };
	setsockopt(to, SOL_SOCKET, SO_RCVTIMEO, &patience, sizeof(patience));
	return to;
no:
	close(to);
	return -1;
}

static int all_of(int of, char *into, size_t len)
{
	for (size_t had = 0; had < len;) {
		ssize_t read_now = read(of, into + had, len - had);
		if (read_now <= 0)
			return 0;
		had += read_now;
	}
	return 1;
}

// Which key is asked for: after Gray et al., "Quickly generating billion-record synthetic databases".
static double zeta, eta, alpha;
#define THETA 0.99
static void popular(void)
{
	for (uint64_t i = 1; i <= keys; i++)
		zeta += pow(1.0 / i, THETA);
	alpha = 1 / (1 - THETA);
	eta = (1 - pow(2.0 / keys, 1 - THETA)) / (1 - (1 + pow(0.5, THETA)) / zeta);
}

static uint64_t drawn(uint64_t seed)
{
	double u = (mixed(seed) >> 11) * 0x1p-53, at = u * zeta;
	uint64_t rank = at < 1 ? 0 : at < 1 + pow(0.5, THETA) ? 1 : (uint64_t)(keys * pow(eta * u - eta + 1, alpha));
	return mixed(rank ^ 0x5bd1e995) % keys;
}

static void *asks(void *number)
{
	uint64_t nth = (uintptr_t)number, key = drawn(mixed(nth + 1) ^ (uint64_t)(from * 1000));
	double due = from + nth / rate;
	char said[SIZE + 16] = "", want[SIZE + 16], ask[32];
	int len = snprintf(ask, sizeof(ask), "GET k%lu\r\n", key), to;
	memcpy(want, "$1000\r\n", 7);
	value(key, want + 7);
	memcpy(want + 7 + SIZE, "\r\n", 2);
	struct timespec then = { .tv_sec = due, .tv_nsec = (due - (uint64_t)due) * 1e9 };
	clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &then, NULL);
	for (;; usleep(2000)) {
		if ((to = connected()) < 0)
			continue;
		// Of another answer than a value only the first bytes are read, and are not what was written.
		int answered = write(to, ask, len) == len && all_of(to, said, 5) &&
			       (memcmp(said, want, 5) || all_of(to, said + 5, 2 + SIZE + 2));
		close(to);
		if (answered)
			break;
	}
	waited[nth] = now() - due;
	if (memcmp(said, want, 7 + SIZE + 2))
		__atomic_add_fetch(&wrong, 1, __ATOMIC_RELAXED);
	return NULL;
}

static int fills(void)
{
	enum { AT_ONCE = 512 };
	static char out[AT_ONCE * (SIZE + 64)], in[AT_ONCE * 5];
	int to;
	// It may have been started just now.
	for (double end = now() + 30; (to = connected()) < 0;) {
		if (now() > end)
			return 0;
		usleep(100000);
	}
	for (uint64_t key = 0; key < keys;) {
		size_t len = 0, many = 0;
		for (; many < AT_ONCE && key < keys; many++, key++) {
			char name[24];
			int named = snprintf(name, sizeof(name), "k%lu", key);
			len += sprintf(out + len, "*3\r\n$3\r\nSET\r\n$%d\r\n%s\r\n$1000\r\n", named, name);
			value(key, out + len);
			len += SIZE;
			memcpy(out + len, "\r\n", 2);
			len += 2;
		}
		for (size_t had = 0; had < len;) {
			ssize_t written = write(to, out + had, len - had);
			if (written <= 0)
				return 0;
			had += written;
		}
		if (!all_of(to, in, many * 5) || memcmp(in, "+OK\r\n", 5))
			return 0;
	}
	return 1;
}

int main(int count, char **said)
{
	if (count < 4 || (strcmp(said[1], "fill") && count != 7)) {
		fprintf(stderr, "cache fill ADDRESS KEYS | cache ask ADDRESS KEYS FROM SECONDS RATE\n");
		return 2;
	}
	server.sin_family = AF_INET;
	server.sin_port = htons(6379);
	inet_pton(AF_INET, said[2], &server.sin_addr);
	keys = strtoull(said[3], NULL, 10);
	if (!strcmp(said[1], "fill")) {
		if (!fills()) {
			fprintf(stderr, "cache: the server does not take the keys\n");
			return 1;
		}
		return 0;
	}
	from = strtod(said[4], NULL);
	rate = strtod(said[6], NULL);
	long many = strtod(said[5], NULL) * rate;
	if (many < 1 || many > MOST) {
		fprintf(stderr, "cache: between 1 and %d requests\n", MOST);
		return 2;
	}
	popular();
	if (now() > from)
		fprintf(stderr, "cache: began %.3f s late\n", now() - from);
	pthread_attr_t small;
	pthread_attr_init(&small);
	pthread_attr_setstacksize(&small, 64 << 10);
	pthread_t requests[many];
	for (long nth = 0; nth < many; nth++)
		if (pthread_create(&requests[nth], &small, asks, (void *)nth)) {
			fprintf(stderr, "cache: no more than %ld requests at once here\n", nth);
			return 1;
		}
	for (long nth = 0; nth < many; nth++)
		pthread_join(requests[nth], NULL);
	printf("{\"wrong\":%lu,\"requests\":[", wrong);
	for (long nth = 0; nth < many; nth++)
		printf("%s[%.3f,%.4f]", nth ? "," : "", nth / rate, waited[nth]);
	printf("]}\n");
	return 0;
}
