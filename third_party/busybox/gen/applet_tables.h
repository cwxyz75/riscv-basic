/* This is a generated file, don't edit */

#define NUM_APPLETS 92
#define KNOWN_APPNAME_OFFSETS 4

const uint16_t applet_nameofs[] ALIGN2 = {
110,
239,
371,
};

const char applet_names[] ALIGN1 = ""
"[" "\0"
"[[" "\0"
"ash" "\0"
"awk" "\0"
"base64" "\0"
"basename" "\0"
"cat" "\0"
"chmod" "\0"
"cksum" "\0"
"cmp" "\0"
"comm" "\0"
"cp" "\0"
"cut" "\0"
"date" "\0"
"dd" "\0"
"df" "\0"
"diff" "\0"
"dirname" "\0"
"du" "\0"
"echo" "\0"
"egrep" "\0"
"env" "\0"
"expand" "\0"
"expr" "\0"
"factor" "\0"
"false" "\0"
"fgrep" "\0"
"find" "\0"
"fold" "\0"
"grep" "\0"
"groups" "\0"
"head" "\0"
"hexdump" "\0"
"hush" "\0"
"id" "\0"
"install" "\0"
"kill" "\0"
"link" "\0"
"ln" "\0"
"logname" "\0"
"ls" "\0"
"md5sum" "\0"
"mkdir" "\0"
"mkfifo" "\0"
"mktemp" "\0"
"mv" "\0"
"nl" "\0"
"nohup" "\0"
"nproc" "\0"
"od" "\0"
"paste" "\0"
"printf" "\0"
"pwd" "\0"
"readlink" "\0"
"realpath" "\0"
"rev" "\0"
"rm" "\0"
"rmdir" "\0"
"sed" "\0"
"seq" "\0"
"sh" "\0"
"sha1sum" "\0"
"sha256sum" "\0"
"sha512sum" "\0"
"shuf" "\0"
"sleep" "\0"
"sort" "\0"
"split" "\0"
"stat" "\0"
"sum" "\0"
"tac" "\0"
"tail" "\0"
"tar" "\0"
"tee" "\0"
"test" "\0"
"time" "\0"
"timeout" "\0"
"touch" "\0"
"tr" "\0"
"true" "\0"
"truncate" "\0"
"tsort" "\0"
"uname" "\0"
"unexpand" "\0"
"uniq" "\0"
"unlink" "\0"
"wc" "\0"
"which" "\0"
"whoami" "\0"
"xargs" "\0"
"xxd" "\0"
"yes" "\0"
;

#define APPLET_NO_ash 2
#define APPLET_NO_awk 3
#define APPLET_NO_base64 4
#define APPLET_NO_basename 5
#define APPLET_NO_cat 6
#define APPLET_NO_chmod 7
#define APPLET_NO_cksum 8
#define APPLET_NO_cmp 9
#define APPLET_NO_comm 10
#define APPLET_NO_cp 11
#define APPLET_NO_cut 12
#define APPLET_NO_date 13
#define APPLET_NO_dd 14
#define APPLET_NO_df 15
#define APPLET_NO_diff 16
#define APPLET_NO_dirname 17
#define APPLET_NO_du 18
#define APPLET_NO_echo 19
#define APPLET_NO_egrep 20
#define APPLET_NO_env 21
#define APPLET_NO_expand 22
#define APPLET_NO_expr 23
#define APPLET_NO_factor 24
#define APPLET_NO_false 25
#define APPLET_NO_fgrep 26
#define APPLET_NO_find 27
#define APPLET_NO_fold 28
#define APPLET_NO_grep 29
#define APPLET_NO_groups 30
#define APPLET_NO_head 31
#define APPLET_NO_hexdump 32
#define APPLET_NO_hush 33
#define APPLET_NO_id 34
#define APPLET_NO_install 35
#define APPLET_NO_kill 36
#define APPLET_NO_link 37
#define APPLET_NO_ln 38
#define APPLET_NO_logname 39
#define APPLET_NO_ls 40
#define APPLET_NO_md5sum 41
#define APPLET_NO_mkdir 42
#define APPLET_NO_mkfifo 43
#define APPLET_NO_mktemp 44
#define APPLET_NO_mv 45
#define APPLET_NO_nl 46
#define APPLET_NO_nohup 47
#define APPLET_NO_nproc 48
#define APPLET_NO_od 49
#define APPLET_NO_paste 50
#define APPLET_NO_printf 51
#define APPLET_NO_pwd 52
#define APPLET_NO_readlink 53
#define APPLET_NO_realpath 54
#define APPLET_NO_rev 55
#define APPLET_NO_rm 56
#define APPLET_NO_rmdir 57
#define APPLET_NO_sed 58
#define APPLET_NO_seq 59
#define APPLET_NO_sh 60
#define APPLET_NO_sha1sum 61
#define APPLET_NO_sha256sum 62
#define APPLET_NO_sha512sum 63
#define APPLET_NO_shuf 64
#define APPLET_NO_sleep 65
#define APPLET_NO_sort 66
#define APPLET_NO_split 67
#define APPLET_NO_stat 68
#define APPLET_NO_sum 69
#define APPLET_NO_tac 70
#define APPLET_NO_tail 71
#define APPLET_NO_tar 72
#define APPLET_NO_tee 73
#define APPLET_NO_test 74
#define APPLET_NO_time 75
#define APPLET_NO_timeout 76
#define APPLET_NO_touch 77
#define APPLET_NO_tr 78
#define APPLET_NO_true 79
#define APPLET_NO_truncate 80
#define APPLET_NO_tsort 81
#define APPLET_NO_uname 82
#define APPLET_NO_unexpand 83
#define APPLET_NO_uniq 84
#define APPLET_NO_unlink 85
#define APPLET_NO_wc 86
#define APPLET_NO_which 87
#define APPLET_NO_whoami 88
#define APPLET_NO_xargs 89
#define APPLET_NO_xxd 90
#define APPLET_NO_yes 91

#ifndef SKIP_applet_main
int (*const applet_main[])(int argc, char **argv) = {
test_main,
test_main,
ash_main,
awk_main,
baseNUM_main,
basename_main,
cat_main,
chmod_main,
cksum_main,
cmp_main,
comm_main,
cp_main,
cut_main,
date_main,
dd_main,
df_main,
diff_main,
dirname_main,
du_main,
echo_main,
grep_main,
env_main,
expand_main,
expr_main,
factor_main,
false_main,
grep_main,
find_main,
fold_main,
grep_main,
id_main,
head_main,
hexdump_main,
hush_main,
id_main,
install_main,
kill_main,
link_main,
ln_main,
logname_main,
ls_main,
md5_sha1_sum_main,
mkdir_main,
mkfifo_main,
mktemp_main,
mv_main,
nl_main,
nohup_main,
nproc_main,
od_main,
paste_main,
printf_main,
pwd_main,
readlink_main,
realpath_main,
rev_main,
rm_main,
rmdir_main,
sed_main,
seq_main,
ash_main,
md5_sha1_sum_main,
md5_sha1_sum_main,
md5_sha1_sum_main,
shuf_main,
sleep_main,
sort_main,
split_main,
stat_main,
sum_main,
tac_main,
tail_main,
tar_main,
tee_main,
test_main,
time_main,
timeout_main,
touch_main,
tr_main,
true_main,
truncate_main,
tsort_main,
uname_main,
expand_main,
uniq_main,
unlink_main,
wc_main,
which_main,
whoami_main,
xargs_main,
xxd_main,
yes_main,
};
#endif

const uint8_t applet_flags[] ALIGN1 = {
0x8f,
0x8c,
0x82,
0xaa,
0xcc,
0x88,
0x8c,
0xa2,
0x22,
0xef,
0xba,
0x8a,
0xe3,
0x3f,
0x8e,
0xa8,
0x22,
0x22,
0x30,
0xcc,
0x33,
0xcc,
0xab,
};

