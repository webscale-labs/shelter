{
  description = "copies";
  inputs = {
    lib.url = "git+file:///tmp/lk/lib"; # ours
    utils.url = "git+file:///tmp/lk/utils";
    api = {
      url = "git+file:///tmp/lk/api";
      inputs.core.inputs.utils.follows = "utils";
      inputs.lib.follows = "lib";
      inputs.new.follows = "utils";
    };
    other.url = "git+file:///tmp/lk/other";
    other.inputs.core.inputs.lib.follows = "lib";
    other.inputs.core.inputs.utils.follows = "utils";
    other.inputs.lib.follows = "lib";
  };
  outputs = { self, ... }: { };
}
