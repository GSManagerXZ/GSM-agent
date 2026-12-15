# 由插件编入固定 argv，仅在已核验的 Linux amd64 项目镜像中执行。
use strict;
my ($dir_id, $src_id, $size, $sha, $name) = @ARGV;
exit 70 unless @ARGV == 5 && $name =~ /\A[^\/\\\x00-\x1f]+\.jar\z/i;
$SIG{ALRM} = sub { exit 75 };
alarm 120;
exit 76 unless -x '/usr/bin/sha256sum';
my ($gid) = split ' ', $);
sysopen(my $dir, 'data', 0x30000) or exit 70; # O_DIRECTORY | O_NOFOLLOW
my @d = stat($dir);
exit 70 unless "$d[0]:$d[1]:$d[4]:$d[5]" eq $dir_id && $d[4] == $> && $d[5] == $gid;
sysopen(my $src, 'tmp/gsm-mod.jar', 0x20800) or exit 70;
my @s = stat($src);
exit 70 unless -f $src && "$s[0]:$s[1]:$s[4]:$s[5]" eq $src_id && $s[7] == $size && ($s[2] & 0222) == 0;
# 只读输入须在创建任何暂存前通过摘要；复制后再次核验匿名文件本身。
sub verified {
    my ($file, $expected) = @_;
    my $pid = open(my $pipe, '-|');
    exit 72 unless defined $pid;
    if (!$pid) {
        open(STDIN, '<&', $file) or exit 72;
        exec { '/usr/bin/sha256sum' } '/usr/bin/sha256sum';
        exit 72;
    }
    my $sum = <$pipe>;
    exit 72 unless close($pipe) && $sum eq "$expected  -\n" && defined sysseek($file, 0, 0);
}
verified($src, $sha);
umask 0022;
# O_TMPFILE | O_RDWR，整个复制与校验期间没有任何可替换的宿主暂存文件名。
sysopen(my $out, 'data', 0x410002, 0644) or exit 71;
my $left = $size;
while ($left > 0) {
    my $n = sysread($src, my $buf, 65536);
    exit 72 unless $n && $n <= $left && syswrite($out, $buf) == $n;
    $left -= $n;
}
exit 72 unless syscall(74, fileno($out)) == 0 && defined sysseek($out, 0, 0); # fsync
verified($out, $sha);
my @f = stat($out);
exit 72 unless $f[0] == $d[0] && $f[3] == 0 && $f[7] == $size;
$| = 1;
print "ready:$f[1]\n";
exit 72 unless <STDIN> eq "commit\n";
# linkat(AT_SYMLINK_FOLLOW) 从持有的匿名文件发布，不要 AT_EMPTY_PATH 的额外能力。
my $fd = '/proc/self/fd/' . fileno($out);
exit 73 unless syscall(265, -100, $fd, fileno($dir), $name, 0x400) == 0;
exit 74 unless syscall(74, fileno($dir)) == 0;
exit 0;
