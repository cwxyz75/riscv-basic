/* `double`, a loadable extension of SQLite (DL7): the SQL function `double_it`. */
#include "sqlite3ext.h"
SQLITE_EXTENSION_INIT1

static void double_it(sqlite3_context *c, int n, sqlite3_value **v) {
    (void)n;
    sqlite3_result_int64(c, 2 * sqlite3_value_int64(v[0]));
}

int sqlite3_double_init(sqlite3 *db, char **error, const sqlite3_api_routines *api) {
    (void)error;
    SQLITE_EXTENSION_INIT2(api);
    return sqlite3_create_function(db, "double_it", 1, SQLITE_UTF8 | SQLITE_DETERMINISTIC, 0, double_it, 0, 0);
}
