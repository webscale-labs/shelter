{
  description = "copies";
  inputs = {
    lib.url = "git+file:///tmp/lk/lib"; # ours
    utils.url = "git+file:///tmp/lk/utils";
    api = {
      url = "git+file:///tmp/lk/api";
    };
    other.url = "git+file:///tmp/lk/other";
  };
  outputs = { self, ... }: { };
}
