/* PostgreSQL's _MSC_VER VA_ARGS_NARGS relies on cl.exe's traditional preprocessor, which
 * clang-cl does not emulate, so pg_query's backend sources get the portable definition.
 * Only those sources sit beside syscache.c, and each includes c.h near the top anyway. */
#if defined(__clang__) && defined(_MSC_VER) && __has_include("src_backend_utils_cache_syscache.c")
#include "c.h"
#undef VA_ARGS_NARGS
#define VA_ARGS_NARGS(...) VA_ARGS_NARGS_(__VA_ARGS__, 63,62,61,60,59,58,57,56,55,54,53,52,51,50,49,48,47,46,45,44,43,42,41,40,39,38,37,36,35,34,33,32,31,30,29,28,27,26,25,24,23,22,21,20,19,18,17,16,15,14,13,12,11,10,9,8,7,6,5,4,3,2,1,0)
#endif
