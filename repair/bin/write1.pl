use strict; use Fcntl;
my($dev,$blk,$oldf,$newf)=@ARGV; my $BS=4096;
sub slurp { open(my $f,"<",$_[0]) or die "open $_[0]: $!"; binmode $f; local $/; my $b=<$f>; length($b)==$BS or die "$_[0] is not one block"; $b }
my($old,$new)=(slurp($oldf),slurp($newf));
sysopen(my $d,$dev,O_RDWR) or die "open $dev: $!";
sub rd { my($b,$n)=@_; my $x=""; sysseek($d,$b*$BS,0) or die "seek: $!"; my $r=sysread($d,$x,$n*$BS); defined $r && $r==$n*$BS or die "read: $!"; $x }
my $before=rd($blk-8,17);
substr($before,8*$BS,$BS) eq $old or die "REFUSED: block $blk does not hold the expected bytes; nothing written\n";
sysseek($d,$blk*$BS,0) or die; my $w=syswrite($d,$new,$BS); defined $w && $w==$BS or die "write: $!";
my $after=rd($blk-8,17); my $want=$before; substr($want,8*$BS,$BS)=$new;
$after eq $want or die "FAILED: readback differs\n"; print "wrote 1 block at $blk; 16 neighbours unchanged; readback equal\n";
